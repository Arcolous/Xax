//! Disposable radio hints. The watcher and opt-in diagnostics write these
//! outside the input loop. Only a reconnect by the same controller can
//! confirm a first encrypted connection.
use super::{Mode, Observation, Profile, Reply, Tx, hardware};
use crate::session::wifi::{Bonds, Mac, Plan};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    signature: [u8; 32],
    reply: Reply,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Working {
    signature: [u8; 32],
    profile: Profile,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    hardware: [u8; 32],
    // The last confirmation supplies the startup role. Keep other proven
    // delivery settings when the next player confirms a different one.
    working: Option<Working>,
    #[serde(default)]
    others: Vec<Working>,
    pending: Vec<Witness>,
}

impl Record {
    fn confirmed(&self) -> impl Iterator<Item = &Working> {
        self.working.iter().chain(&self.others)
    }

    fn signature(&self, peer: Mac, profile: Profile) -> io::Result<[u8; 32]> {
        // A reconnect normally has no pairing exchange.
        Ok(openssl::sha::sha256(&serde_json::to_vec(&(
            self.hardware,
            peer,
            profile.go,
            profile.channel,
            profile.down,
            profile.tx,
        ))?))
    }
}

const LIMIT: usize = crate::session::MAX_SLOTS as usize;
// Room for one working profile and one pending witness per slot.
const MAX_BYTES: u64 = 8192;

pub(in crate::session::wifi) struct Cache {
    path: PathBuf,
    record: Record,
}

fn fingerprint(device: &Path, caps: hardware::TxCapabilities) -> Option<[u8; 32]> {
    let card = hardware::Device::read(device);
    let read = |name: &str| fs::read_to_string(device.join(name)).ok();
    // Many drivers do not publish a firmware revision. Scope their hints
    // to one boot so a firmware update cannot silently inherit them.
    let firmware = read("firmware_version").filter(|s| !s.trim().is_empty());
    let boot = if firmware.is_none() {
        Some(fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?)
    } else {
        None
    };
    let values = (
        1,
        card.driver?,
        card.bus,
        card.vendor,
        card.product,
        device
            .parent()
            .and_then(|phy| fs::read_to_string(phy.join("macaddress")).ok()),
        read("driver/module/version"),
        read("driver/module/srcversion"),
        fs::read_to_string("/proc/sys/kernel/osrelease").ok()?,
        firmware,
        boot,
        caps,
    );
    Some(openssl::sha::sha256(&serde_json::to_vec(&values).ok()?))
}

impl Cache {
    pub(in crate::session::wifi) fn open(plan: &Plan, native: Mac, bonds: &Bonds) -> Option<Self> {
        let mode = match plan.mode {
            Mode::Dedicated(None) => "dedicated",
            Mode::Dedicated(Some(_)) => "fixed",
            Mode::Share => "shared",
            Mode::Independent => "independent",
            Mode::Receiver { .. } => return None,
        };
        let device = PathBuf::from(format!("/sys/class/ieee80211/phy{}/device", plan.phy));
        let hardware = fingerprint(&device, plan.tx)?;
        let path = bonds
            .channel_path(native)
            .with_extension(format!("wifi-{mode}.json"));
        Some(Self::load(path, hardware))
    }

    fn load(path: PathBuf, hardware: [u8; 32]) -> Self {
        let read = || -> Option<Record> {
            let file = File::options()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(&path)
                .ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || meta.len() > MAX_BYTES {
                return None;
            }
            let record: Record = serde_json::from_reader(file.take(MAX_BYTES + 1)).ok()?;
            (record.hardware == hardware
                && record.pending.len() <= LIMIT
                && record.others.len() < LIMIT)
                .then_some(record)
        };
        let record = read().unwrap_or(Record {
            hardware,
            working: None,
            others: Vec::new(),
            pending: Vec::new(),
        });
        Self { path, record }
    }

    // Resolve the hashes once at startup. An unpaired controller cannot
    // influence the role, even when it was the most recent confirmation.
    pub(in crate::session::wifi) fn profiles(
        &self,
        bonds: &Bonds,
        caps: hardware::TxCapabilities,
    ) -> Vec<(Mac, Profile)> {
        let record = &self.record;
        record
            .confirmed()
            .filter_map(|entry| {
                let p = entry.profile;
                if !super::super::interface::CHANNELS.contains(&p.channel)
                    || (p.tx == Tx::Uapsd && !(caps.new_station && caps.ap_uapsd))
                    || (p.reply != Reply::Ap
                        && !caps.basic_rates[super::super::pairing::band(p.channel)])
                    || (p.reply == Reply::Prepared && !caps.new_station)
                {
                    return None;
                }
                let peer = bonds
                    .paired()
                    .keys()
                    .copied()
                    .find(|&mac| record.signature(mac, p).ok() == Some(entry.signature))?;
                Some((peer, p))
            })
            .collect()
    }

    pub(in crate::session::wifi) fn remember(&mut self, observations: Vec<Observation>) {
        if observations.is_empty() {
            return;
        }
        if let Err(e) = self.store(observations) {
            eprintln!("Cannot save Wi-Fi settings: {e}");
        }
    }

    pub(in crate::session::wifi) fn store(
        &mut self,
        observations: Vec<Observation>,
    ) -> io::Result<()> {
        let record = &mut self.record;
        let mut changed = false;
        for Observation {
            peer,
            mut profile,
            reply_confirmed,
        } in observations
        {
            // A reconnect has no pairing exchange. Retain the unambiguous
            // reply from enrollment when the same link settings work again.
            let signature = record.signature(peer, profile)?;
            if let Some(i) = record.pending.iter().position(|w| w.signature == signature) {
                let previous = record.pending.remove(i);
                if !reply_confirmed {
                    profile.reply = previous.reply;
                }
                // Replace only the same controller's settings for this radio
                // context. Another band or role may need different delivery.
                let mut others = Vec::new();
                for old in record
                    .working
                    .take()
                    .into_iter()
                    .chain(std::mem::take(&mut record.others))
                {
                    let p = old.profile;
                    if !p.same_radio(profile) || old.signature != record.signature(peer, p)? {
                        others.push(old);
                    }
                }
                others.truncate(LIMIT - 1);
                record.others = others;
                record.working = Some(Working { signature, profile });
            } else {
                if let Some(known) = record.confirmed().find(|w| w.signature == signature) {
                    if !reply_confirmed {
                        profile.reply = known.profile.reply;
                    }
                    // A previously working role can become usable again after
                    // another role fails. Reconfirm before changing startup.
                    if known.profile == profile
                        && record
                            .confirmed()
                            .find(|w| w.profile.channel == profile.channel)
                            .is_some_and(|w| w.profile.same_radio(profile))
                    {
                        continue;
                    }
                }
                if record.pending.len() == LIMIT {
                    record.pending.remove(0);
                }
                record.pending.push(Witness {
                    signature,
                    reply: profile.reply,
                });
            }
            changed = true;
        }
        if changed {
            crate::bonds::replace_state_file(&self.path, |f| {
                Ok(serde_json::to_writer(f, &record)?)
            })?;
            File::open(self.path.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::wifi::hardware::tests::FULL_TX;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn a_reconnect_confirms_the_same_controller_and_settings_across_processes() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-hints-XXXXXX")?;
        let path = dir.join("card.json");
        let load = || Cache::load(path.clone(), [1; 32]);
        let a = Bonds::fixture([[2; 6]]);
        let hint = || load().profiles(&a, FULL_TX).first().map(|&(_, p)| p);
        let profile = Profile {
            go: true,
            down: true,
            channel: 36,
            tx: Tx::Uapsd,
            reply: Reply::Monitor,
        };
        let first = Observation {
            peer: [2; 6],
            profile,
            reply_confirmed: true,
        };
        load().store(vec![first])?;
        assert_eq!(hint(), None);
        let reconnect = Observation {
            reply_confirmed: false,
            profile: Profile {
                reply: Reply::Ap,
                ..profile
            },
            ..first
        };
        load().store(vec![
            Observation {
                peer: [4; 6],
                ..reconnect
            },
            Observation {
                profile: Profile {
                    channel: 1,
                    ..profile
                },
                ..first
            },
        ])?;
        assert_eq!(hint(), None);
        load().store(vec![reconnect])?;
        assert_eq!(hint(), Some(profile));
        assert!(
            load()
                .profiles(&Bonds::fixture([[4; 6]]), FULL_TX)
                .is_empty()
        );
        assert_eq!(
            load().profiles(&Bonds::fixture([[2; 6], [4; 6]]), FULL_TX),
            [([2; 6], profile)]
        );
        // A newly verified route can supersede an existing working profile
        // when a plain reconnect still reports the old preference.
        let changed = Observation {
            reply_confirmed: true,
            ..reconnect
        };
        load().store(vec![changed])?;
        assert_eq!(hint(), Some(profile));
        load().store(vec![Observation {
            reply_confirmed: false,
            ..first
        }])?;
        assert_eq!(hint(), Some(changed.profile));
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert!(
            load()
                .profiles(&a, hardware::TxCapabilities::default())
                .is_empty()
        );
        assert!(
            Cache::load(path.clone(), [3; 32])
                .profiles(&a, FULL_TX)
                .is_empty()
        );
        let linked = dir.join("linked");
        symlink(&path, &linked)?;
        assert!(Cache::load(linked, [1; 32]).record.working.is_none());
        for contents in [vec![0; MAX_BYTES as usize + 1], b"{invalid".to_vec()] {
            fs::write(&path, contents)?;
            assert_eq!(hint(), None);
        }
        fs::remove_dir_all(dir)
    }

    #[test]
    fn confirmed_delivery_survives_other_players_and_profile_updates() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-players-XXXXXX")?;
        let path = dir.join("shared.json");
        let load = || Cache::load(path.clone(), [1; 32]);
        let mut pads = Vec::new();
        for id in 1..=crate::session::MAX_SLOTS {
            let peer = [id * 2; 6];
            pads.push(peer);
            let observation = Observation {
                peer,
                profile: Profile {
                    go: true,
                    down: false,
                    channel: 36,
                    tx: if id % 2 == 0 {
                        Tx::DriverRate
                    } else {
                        Tx::Uapsd
                    },
                    reply: Reply::Ap,
                },
                reply_confirmed: false,
            };
            for _ in 0..2 {
                load().store(vec![observation])?;
            }
            if id == 1 {
                // A file written before multiplayer hints must still load.
                let mut file: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
                file.as_object_mut().unwrap().remove("others");
                fs::write(&path, serde_json::to_vec(&file)?)?;
            }
            let mut other = observation;
            other.profile.channel = 161;
            load().store(vec![other])?;
        }
        assert!(fs::metadata(&path)?.len() <= MAX_BYTES);
        let bonds = Bonds::fixture(pads.clone());
        let profiles = load().profiles(&bonds, FULL_TX);
        assert_eq!(profiles.len(), LIMIT);
        let radio = super::super::Adaptive::new(Mode::Share, FULL_TX, true, false, profiles);
        assert_eq!(radio.select(pads[0], 36), Tx::Uapsd);
        assert_eq!(radio.select(pads[1], 36), Tx::DriverRate);
        assert_eq!(radio.select(pads[0], 161), Tx::Fixed);
        let changed = Observation {
            peer: pads[0],
            profile: Profile {
                go: true,
                channel: 36,
                down: false,
                tx: Tx::Fixed,
                reply: Reply::Ap,
            },
            reply_confirmed: false,
        };
        load().store(vec![changed])?;
        load().store(vec![changed])?;
        let profiles = load().profiles(&bonds, FULL_TX);
        assert_eq!(profiles.len(), LIMIT);
        assert_eq!(profiles[0], (pads[0], changed.profile));
        assert_eq!(
            load().profiles(&Bonds::fixture([pads[1]]), FULL_TX).len(),
            1
        );
        fs::remove_dir_all(dir)
    }

    #[test]
    fn reverified_role_can_replace_a_newer_preference_without_losing_a_pairing_route()
    -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-roles-XXXXXX")?;
        let load = || Cache::load(dir.join("shared.json"), [1; 32]);
        let a = Observation {
            peer: [2; 6],
            profile: Profile {
                go: false,
                down: false,
                channel: 36,
                tx: Tx::DriverRate,
                reply: Reply::Monitor,
            },
            reply_confirmed: true,
        };
        let b = Observation {
            peer: [4; 6],
            profile: Profile {
                go: true,
                reply: Reply::Ap,
                ..a.profile
            },
            reply_confirmed: false,
        };
        let saved = Observation {
            profile: Profile {
                reply: Reply::Ap,
                ..a.profile
            },
            reply_confirmed: false,
            ..a
        };
        let bonds = Bonds::fixture([a.peer, b.peer]);
        load().store(vec![a, saved, b, b])?;
        load().store(vec![saved])?;
        assert_eq!(load().profiles(&bonds, FULL_TX)[0].1, b.profile);
        load().store(vec![saved])?;
        assert_eq!(
            load().profiles(&bonds, FULL_TX),
            [(a.peer, a.profile), (b.peer, b.profile)]
        );
        fs::remove_dir_all(dir)
    }

    #[test]
    fn hardware_driver_firmware_and_capability_changes_invalidate_preferences() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-id-XXXXXX")?;
        let id = || fingerprint(&dir, FULL_TX).unwrap();
        assert!(fingerprint(&dir, FULL_TX).is_none());
        symlink("../driver-one", dir.join("driver"))?;
        let initial = id();
        assert_eq!(id(), initial);
        fs::write(dir.join("firmware_version"), "1.0")?;
        let firmware = id();
        assert_ne!(firmware, initial);
        fs::write(dir.join("firmware_version"), "1.1")?;
        assert_ne!(id(), firmware);
        let current = id();
        fs::write(dir.join("device"), "0x0001")?;
        assert_ne!(id(), current);
        let current = id();
        fs::remove_file(dir.join("driver"))?;
        symlink("../driver-two", dir.join("driver"))?;
        assert_ne!(id(), current);
        assert_ne!(
            Some(id()),
            fingerprint(&dir, hardware::TxCapabilities::default())
        );
        fs::remove_dir_all(dir)
    }
}
