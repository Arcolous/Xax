// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Private, disposable reply timings for a physical card. Only the watcher
//! serializes measurements. Live input never opens files or hashes identities.
use super::{Bonds, Mac, Mode, adaptive, hardware, interface};
use crate::status::{TimingContext, TimingMode, TimingProfile, Timings};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::SystemTime,
};

const LIMIT: usize = crate::session::MAX_SLOTS as usize * 2;
const MAX_BYTES: u64 = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    hardware: [u8; 32],
    entries: Vec<Entry>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    signature: [u8; 32],
    profile: TimingProfile,
}

#[derive(Clone, Copy)]
pub(super) struct Sample {
    peer: Mac,
    enrolled: Option<SystemTime>,
    profile: TimingProfile,
}

impl Sample {
    // When disconnected sharing already prefers an unconfirmed 5 GHz
    // channel over a saved 2.4 GHz one, use an equally permitted 5 GHz
    // channel with confirmed input on this role. Never add frequencies
    // or displace a confirmed first choice.
    pub fn prefer_five(samples: &[Self], scan: &mut [u8], go: bool) -> bool {
        if scan.first().is_none_or(|ch| *ch < 36) {
            return false;
        }
        for sample in samples {
            let context = sample.profile.context;
            if context.mode == TimingMode::Independent
                && context.group_owner == go
                && sample.profile.replies.active.is_some()
                && context.channel >= 36
                && let Some(i) = scan.iter().position(|&ch| ch == context.channel)
            {
                scan.swap(0, i);
                return true;
            }
        }
        false
    }

    fn signature(&self, hardware: [u8; 32]) -> io::Result<[u8; 32]> {
        let input = (hardware, self.peer, self.enrolled, self.profile);
        Ok(openssl::sha::sha256(&serde_json::to_vec(&input)?))
    }
}

impl TimingProfile {
    fn valid(self) -> bool {
        if let Some(period) = self.direct_report_us {
            return interface::CHANNELS.contains(&self.context.channel)
                && (2_000..20_000).contains(&period)
                && self.replies == Timings::default();
        }
        interface::CHANNELS.contains(&self.context.channel)
            && self.replies != Timings::default()
            && self.replies.active.is_none_or(|t| t.valid(false))
            && self.replies.idle.is_none_or(|t| t.valid(true))
    }
}

pub(super) struct Store {
    path: PathBuf,
    hardware: [u8; 32],
}

impl Store {
    pub fn open(name: &str, caps: hardware::TxCapabilities) -> Option<Self> {
        let phy = PathBuf::from("/sys/class/net").join(name).join("phy80211");
        let permanent = fs::read_to_string(phy.join("macaddress")).ok()?;
        let native = interface::card_address(permanent.trim());
        let hardware = adaptive::radio_fingerprint(&phy.join("device"), caps, false)?;
        let path = Bonds::state_dir()
            .ok()?
            .join(crate::hex(&native))
            .with_extension("wifi-timing-v1.json");
        Some(Self { path, hardware })
    }

    fn entries(&self) -> io::Result<Vec<Entry>> {
        let file = match File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.path)
        {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            result => result?,
        };
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let record: Record = serde_json::from_reader(file.take(MAX_BYTES + 1))?;
        if record.hardware != self.hardware {
            return Ok(vec![]);
        }
        if record.entries.len() > LIMIT
            || record
                .entries
                .iter()
                .any(|entry| entry.profile.direct_report_us.is_some() || !entry.profile.valid())
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(record.entries)
    }

    pub fn load(&self, bonds: &Bonds) -> Vec<Sample> {
        self.entries()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|entry| {
                bonds.paired().iter().find_map(|(&peer, bond)| {
                    let sample = Sample {
                        peer,
                        enrolled: bond.enrolled_at,
                        profile: entry.profile,
                    };
                    (sample.signature(self.hardware).ok()? == entry.signature).then_some(sample)
                })
            })
            .collect()
    }

    pub fn save(&self, samples: Vec<Sample>) -> io::Result<()> {
        let mut record = Record {
            hardware: self.hardware,
            entries: vec![],
        };
        for sample in samples.into_iter().take(LIMIT) {
            record.entries.push(Entry {
                signature: sample.signature(self.hardware)?,
                profile: sample.profile,
            });
        }
        crate::bonds::replace_state_file(&self.path, |file| {
            Ok(serde_json::to_writer(file, &record)?)
        })?;
        File::open(self.path.parent().unwrap())?.sync_all()
    }
}

pub(super) struct Profiles {
    pub mode: TimingMode,
    pub group_owner: bool,
    pub station_lowered: bool,
    samples: Vec<Sample>,
    dirty: bool,
}

impl Profiles {
    pub fn new(mode: Mode, group_owner: bool, station_lowered: bool, samples: Vec<Sample>) -> Self {
        let mode = match mode {
            Mode::Dedicated(_) => TimingMode::Dedicated,
            Mode::Share => TimingMode::Shared,
            Mode::Independent => TimingMode::Independent,
            Mode::Receiver { .. } => unreachable!(),
        };
        Self {
            mode,
            group_owner,
            station_lowered,
            samples,
            dirty: false,
        }
    }

    pub fn get(
        &self,
        peer: Mac,
        enrolled: Option<SystemTime>,
        context: TimingContext,
    ) -> Option<Timings> {
        self.samples
            .iter()
            .find(|s| s.peer == peer && s.enrolled == enrolled && s.profile.context == context)
            .map(|s| s.profile.replies)
    }

    pub fn update(&mut self, peer: Mac, enrolled: Option<SystemTime>, profile: TimingProfile) {
        let previous = self
            .get(peer, enrolled, profile.context)
            .unwrap_or_default();
        if previous == profile.replies {
            return;
        }
        self.samples.retain(|s| {
            s.peer != peer || (s.enrolled == enrolled && s.profile.context != profile.context)
        });
        if profile.valid() {
            self.samples.insert(
                0,
                Sample {
                    peer,
                    enrolled,
                    profile,
                },
            );
            self.samples.truncate(LIMIT);
        }
        self.dirty = true;
    }

    pub fn forget(&mut self, peer: Mac) {
        let len = self.samples.len();
        self.samples.retain(|s| s.peer != peer);
        self.dirty |= self.samples.len() != len;
    }

    pub fn flush(&mut self, guard: &interface::Guard) {
        if std::mem::take(&mut self.dirty) {
            *guard.timings.lock().unwrap() = Some(self.samples.clone());
        }
    }
}

// This is also the diagnostic schema. Do not serialize Record, Sample,
// arbitrary interface data or any address-derived discriminator.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Export {
    live: Option<TimingProfile>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    live_controllers: BTreeMap<u8, TimingProfile>,
    saved: Option<Vec<TimingProfile>>,
}

impl Export {
    pub fn collect(name: &str, tx: hardware::TxCapabilities) -> Self {
        let snapshot = crate::status::read(&format!("wifi:{name}")).ok();
        let live = snapshot
            .as_ref()
            .and_then(|s| s.timing_profile)
            .filter(|p| p.valid());
        let mut live_controllers = snapshot.map(|s| s.live_controllers).unwrap_or_default();
        live_controllers
            .retain(|slot, p| (1..=crate::session::MAX_SLOTS).contains(slot) && p.valid());
        // A desktop client can query the running driver. Never imply that
        // an unprivileged empty state directory describes the root service.
        let saved = nix::unistd::Uid::effective()
            .is_root()
            .then(|| Store::open(name, tx)?.entries().ok())
            .flatten()
            .map(|entries| entries.into_iter().map(|entry| entry.profile).collect());
        Self {
            live,
            live_controllers,
            saved,
        }
    }

    pub fn describe(&self) {
        for (source, p) in self
            .live
            .iter()
            .map(|p| ("live".to_owned(), p))
            .chain(
                self.live_controllers
                    .iter()
                    .filter(|(slot, _)| (1..=crate::session::MAX_SLOTS).contains(*slot))
                    .map(|(slot, p)| (format!("live slot {slot}"), p)),
            )
            .chain(
                self.saved
                    .iter()
                    .flatten()
                    .take(LIMIT)
                    .map(|p| ("saved".to_owned(), p)),
            )
            .filter(|(_, p)| p.valid())
        {
            if let Some(period) = p.direct_report_us {
                println!(
                    "  Reply timing ({source}) · {:04x}:{:04x} · {:?} channel {} · direct empty replies · {} µs report period",
                    p.context.vendor, p.context.product, p.context.mode, p.context.channel, period
                );
                continue;
            }
            let delay = |t: Option<crate::status::ReplyTiming>| {
                t.map_or_else(
                    || "unconfirmed".to_owned(),
                    |t| format!("{} µs on {} µs", t.delay_us, t.interval_us),
                )
            };
            println!(
                "  Reply timing ({source}) · {:04x}:{:04x} · {:?} channel {} · active {} · idle {}",
                p.context.vendor,
                p.context.product,
                p.context.mode,
                p.context.channel,
                delay(p.replies.active),
                delay(p.replies.idle)
            );
        }
    }
}

pub(super) fn export(name: &str, output: Option<&str>) -> io::Result<()> {
    use std::io::Write;
    let card = interface::fixture::capture(name, None)?;
    let timings = Export::collect(name, card.tx);
    if timings.saved.is_none() {
        eprintln!("Saved timing profiles unavailable. Use sudo to include the system cache.");
    }
    if timings.live.is_none()
        && timings.live_controllers.is_empty()
        && timings.saved.as_ref().is_none_or(Vec::is_empty)
    {
        eprintln!("No confirmed timings available for this card.");
    }
    let report = &card.report;
    let value = serde_json::json!({
        "schema": 1,
        "xax": crate::VERSION,
        "hardware": report["hardware"],
        "driver": report["driver"],
        "firmware": report["firmware"],
        "kernel": report["kernel"],
        "timing_profiles": timings,
    });
    let text = serde_json::to_string_pretty(&value)?;
    if let Some(path) = output {
        let mut file = super::diagnose::private_file(std::path::Path::new(path))?;
        writeln!(file, "{text}")?;
    } else {
        println!("{text}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::ReplyTiming;

    fn profile() -> TimingProfile {
        TimingProfile {
            direct_report_us: None,
            context: TimingContext {
                mode: TimingMode::Independent,
                group_owner: true,
                station_lowered: false,
                driver_rate: false,
                channel: 161,
                vendor: 0x045e,
                product: 0x0b12,
                firmware: [5, 9, 2709, 0],
            },
            replies: Timings {
                active: Some(ReplyTiming {
                    report_us: 8000,
                    interval_us: 8000,
                    delay_us: 3758,
                }),
                idle: Some(ReplyTiming {
                    report_us: 8000,
                    interval_us: 65000,
                    delay_us: 61453,
                }),
            },
        }
    }

    #[test]
    fn timing_cache_round_trip_is_private_and_bound_to_radio_peer_and_enrollment() -> io::Result<()>
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = nix::unistd::mkdtemp("/tmp/xax-timing-XXXXXX")?;
        let path = dir.join("timing");
        let store = Store {
            path: path.clone(),
            hardware: [9; 32],
        };
        let peer = [18, 33, 41, 99, 111, 126];
        let other = [18, 33, 41, 99, 111, 127];
        let bonds = Bonds::fixture([peer, other]);
        let profile = profile();
        store.save(vec![Sample {
            peer,
            enrolled: None,
            profile,
        }])?;
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        let raw = fs::read_to_string(&path)?;
        assert!(!raw.contains("18,33,41,99,111,126"));
        let next = Store {
            path: path.clone(),
            hardware: [9; 32],
        };
        let hints = Profiles::new(Mode::Independent, true, false, next.load(&bonds));
        assert_eq!(
            hints.get(peer, None, profile.context),
            Some(profile.replies)
        );
        assert_eq!(hints.get(other, None, profile.context), None);
        assert_eq!(
            hints.get(peer, Some(SystemTime::now()), profile.context),
            None
        );
        for context in [
            TimingContext {
                mode: TimingMode::Shared,
                ..profile.context
            },
            TimingContext {
                channel: 44,
                ..profile.context
            },
            TimingContext {
                group_owner: false,
                ..profile.context
            },
            TimingContext {
                driver_rate: true,
                ..profile.context
            },
            TimingContext {
                firmware: [1, 0, 0, 1],
                ..profile.context
            },
            TimingContext {
                product: 0x02d1,
                ..profile.context
            },
        ] {
            assert_eq!(hints.get(peer, None, context), None);
        }
        assert!(store.load(&Bonds::fixture([other])).is_empty());
        assert!(
            Store {
                path: path.clone(),
                hardware: [8; 32]
            }
            .load(&bonds)
            .is_empty()
        );
        fs::write(&path, raw.replace("3758", "4123"))?;
        assert!(store.load(&bonds).is_empty());
        fs::write(&path, raw.replace("61453", "4294967295"))?;
        assert!(store.entries().is_err());
        fs::write(&path, "[]")?;
        assert!(store.load(&bonds).is_empty());
        fs::write(&path, vec![0; MAX_BYTES as usize + 1])?;
        assert!(store.entries().is_err());
        fs::remove_file(&path)?;
        std::os::unix::fs::symlink("/dev/null", &path)?;
        assert!(store.entries().is_err());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn only_changes_are_queued_and_failed_phases_are_removed_independently() {
        let guard = interface::Guard::default();
        let mut hints = Profiles::new(Mode::Independent, true, false, vec![]);
        let mut p = profile();
        let peer = [8; 6];
        hints.update(peer, None, p);
        hints.flush(&guard);
        assert_eq!(guard.timings.lock().unwrap().take().unwrap()[0].profile, p);
        hints.update(peer, None, p);
        hints.flush(&guard);
        assert!(guard.timings.lock().unwrap().is_none());
        p.replies.active = None;
        hints.update(peer, None, p);
        hints.flush(&guard);
        assert_eq!(guard.timings.lock().unwrap().take().unwrap()[0].profile, p);
        for n in 0..=LIMIT {
            hints.update([n as u8; 6], None, p);
        }
        assert_eq!(hints.samples.len(), LIMIT);
        hints.forget(peer);
        hints.flush(&guard);
        assert!(
            guard
                .timings
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .iter()
                .all(|sample| sample.peer != peer)
        );
        p.replies.idle = None;
        assert!(!p.valid());
    }

    #[test]
    fn public_export_has_only_card_configuration_controller_model_and_delays() {
        let p = profile();
        let export = Export {
            live: Some(p),
            live_controllers: BTreeMap::new(),
            saved: Some(vec![p]),
        };
        let json = serde_json::to_string(&export).unwrap();
        for field in [
            "signature",
            "peer",
            "hardware",
            "mac",
            "ssid",
            "name",
            "enrolled",
            "serial",
            "address",
        ] {
            assert!(!json.contains(field));
        }
        assert!(json.contains("61453"));
        assert_eq!(serde_json::from_str::<Export>(&json).unwrap().live, Some(p));
        assert!(!json.contains("live_controllers"));
    }

    #[test]
    fn simultaneous_profiles_replay_by_slot_even_for_identical_models() {
        let direct = |period| TimingProfile {
            replies: Timings::default(),
            direct_report_us: Some(period),
            ..profile()
        };
        let export = Export {
            live_controllers: BTreeMap::from([(1, direct(7982)), (2, direct(8016))]),
            ..Export::default()
        };
        let json = serde_json::to_value(&export).unwrap();
        assert!(json["live"].is_null());
        assert_eq!(json["live_controllers"]["2"]["direct_report_us"], 8016);
        assert_eq!(
            serde_json::from_value::<Export>(json)
                .unwrap()
                .live_controllers,
            export.live_controllers
        );
    }

    #[test]
    fn a_timing_hint_never_adds_a_channel_or_overrides_the_band_or_role() {
        let sample = Sample {
            peer: [1; 6],
            enrolled: None,
            profile: profile(),
        };
        let mut scan = [36, 1, 161];
        assert!(!Sample::prefer_five(&[sample], &mut scan, false));
        assert_eq!(scan, [36, 1, 161]);
        assert!(!Sample::prefer_five(&[sample], &mut scan[..2], true));
        assert!(!Sample::prefer_five(&[sample], &mut scan[1..], true));
        assert!(Sample::prefer_five(&[sample], &mut scan, true));
        assert_eq!(scan, [161, 1, 36]);
    }
}
