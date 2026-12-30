// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Disposable radio hints. The watcher and opt-in diagnostics write these
//! outside the input loop. Only a reconnect by the same controller can
//! confirm a first encrypted connection.
use super::{Mode, Observation, Outcome, Profile, Reply, Tx, hardware};
use crate::session::wifi::{Bonds, Mac, Plan};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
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
    // The last confirmation wins ties. Keep other proven delivery
    // settings when the next player confirms a different one.
    working: Option<Working>,
    #[serde(default)]
    others: Vec<Working>,
    pending: Vec<Witness>,
    #[serde(default)]
    ratings: Vec<Rating>,
    #[serde(default)]
    stalled: Option<(bool, u8, u64)>,
}

// Keep failure and performance evidence separate from verification.
// A score alone cannot confirm a configuration or a pairing route.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rating {
    signature: [u8; 32],
    profile: Profile,
    score: i8,
    failures: u8,
    updated: u64,
}

const COOLDOWN: u64 = 30 * 60;
const MAX_AGE: u64 = 7 * 86400;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl Rating {
    fn cooling(&self, time: u64) -> bool {
        self.failures >= 2
            && time
                .checked_sub(self.updated)
                .is_some_and(|age| age < COOLDOWN)
    }

    fn observe(&mut self, outcome: Outcome, time: u64) {
        if time
            .checked_sub(self.updated)
            .is_none_or(|age| age >= COOLDOWN)
        {
            self.failures = 0;
        }
        let delta = match outcome {
            Outcome::Failed => {
                self.failures = self.failures.saturating_add(1);
                -3
            }
            Outcome::Quality(true) => 2,
            Outcome::Quality(false) => -2,
            Outcome::Input(ms) => {
                self.failures = 0;
                if (1..=2000).contains(&ms) { 2 } else { 1 }
            }
        };
        self.score = self.score.saturating_add(delta).clamp(-8, 8);
        self.updated = time;
    }
}

impl Record {
    fn rate(&mut self, signature: [u8; 32], mut profile: Profile, outcome: Outcome, time: u64) {
        // A failed connection is never a witness for a pairing path.
        profile.reply = Reply::Ap;
        let mut rating = if let Some(i) = self.ratings.iter().position(|r| r.signature == signature)
        {
            self.ratings.remove(i)
        } else {
            Rating {
                signature,
                profile,
                score: 0,
                failures: 0,
                updated: time,
            }
        };
        rating.observe(outcome, time);
        self.ratings.insert(0, rating);
        self.ratings.truncate(LIMIT * 2);
    }

    fn confirmed(&self) -> impl Iterator<Item = &Working> {
        self.working.iter().chain(&self.others)
    }

    fn matching_peer(&self, bonds: &Bonds, profile: Profile, signature: [u8; 32]) -> Option<Mac> {
        bonds.paired().iter().find_map(|(&mac, saved)| {
            (self.signature(mac, saved.enrolled_at, profile).ok() == Some(signature)).then_some(mac)
        })
    }

    fn signature(
        &self,
        peer: Mac,
        enrolled_at: Option<std::time::SystemTime>,
        profile: Profile,
    ) -> io::Result<[u8; 32]> {
        // A reconnect normally has no pairing exchange.
        let base = (
            self.hardware,
            peer,
            profile.go,
            profile.channel,
            profile.down,
            profile.tx,
        );
        // Preserve old signatures for default pacing. A new play setting
        // needs its own matching input and reconnect.
        let bytes = if let Some(enrolled_at) = enrolled_at {
            serde_json::to_vec(&(base, profile.play, enrolled_at))?
        } else if profile.play == super::Play::default() {
            serde_json::to_vec(&base)?
        } else {
            serde_json::to_vec(&(base, profile.play))?
        };
        Ok(openssl::sha::sha256(&bytes))
    }
}

const LIMIT: usize = crate::session::MAX_SLOTS as usize;
// Room for one working profile and one pending witness per slot.
const MAX_BYTES: u64 = 32768;

pub(in crate::session::wifi) struct Cache {
    path: PathBuf,
    record: Record,
}

fn fingerprint(device: &Path, caps: hardware::TxCapabilities) -> Option<[u8; 32]> {
    radio_fingerprint(device, caps, true)
}

// Delivery settings can change the transport. Reply timing is checked
// against fresh polls and input, so it may survive an unknown firmware
// version across boots. A published revision always participates.
pub(in crate::session::wifi) fn radio_fingerprint(
    device: &Path,
    caps: hardware::TxCapabilities,
    boot_scoped: bool,
) -> Option<[u8; 32]> {
    let card = hardware::Device::read(device);
    let read = |name: &str| fs::read_to_string(device.join(name)).ok();
    // Many drivers do not publish a firmware revision. Scope their hints
    // to one boot so a firmware update cannot silently inherit them.
    let firmware = read("firmware_version").filter(|s| !s.trim().is_empty());
    let boot = if boot_scoped && firmware.is_none() {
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
        // Optional playback rates are rechecked on each stream. They
        // cannot select a setup or reply profile. Preserve the v1 bytes
        // so an upgrade doesn't discard working timings on every card.
        hardware::TxCapabilities {
            stereo_18_5ghz: false,
            stereo_36_5ghz: false,
            stereo_54_5ghz: false,
            ..caps
        },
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
            let mut record: Record = serde_json::from_reader(file.take(MAX_BYTES + 1)).ok()?;
            if record.ratings.len() > LIMIT * 2 {
                return None;
            }
            let time = now();
            record
                .ratings
                .retain(|r| time.checked_sub(r.updated).is_some_and(|age| age < MAX_AGE));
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
            ratings: Vec::new(),
            stalled: None,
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
        let time = now();
        let mut ranked = record
            .confirmed()
            .filter_map(|entry| {
                let rating = record
                    .ratings
                    .iter()
                    .find(|r| r.signature == entry.signature);
                if rating.is_some_and(|r| r.cooling(time)) {
                    return None;
                }
                Some((rating.map_or(0, |r| r.score), entry))
            })
            .collect::<Vec<_>>();
        // Preserve the most recently verified order on ties.
        ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        ranked
            .into_iter()
            .filter_map(|(_, entry)| {
                let p = entry.profile;
                if !p.play.valid(p.tx)
                    || !super::super::interface::CHANNELS.contains(&p.channel)
                    || (p.tx == Tx::Uapsd && !caps.can_use_uapsd())
                    || (p.reply != Reply::Ap
                        && !caps.basic_rates[super::super::pairing::band(p.channel)])
                    || (p.reply == Reply::Prepared && !caps.new_station)
                {
                    return None;
                }
                let peer = record.matching_peer(bonds, p, entry.signature)?;
                Some((peer, p))
            })
            .collect()
    }

    pub(in crate::session::wifi) fn cooling(&self, bonds: &Bonds) -> Vec<(Mac, Profile, Instant)> {
        let time = now();
        let start = Instant::now();
        self.record
            .ratings
            .iter()
            .filter(|r| r.cooling(time))
            .filter_map(|r| {
                let peer = self.record.matching_peer(bonds, r.profile, r.signature)?;
                let remaining = COOLDOWN - (time - r.updated);
                Some((peer, r.profile, start + Duration::from_secs(remaining)))
            })
            .collect()
    }

    pub(in crate::session::wifi) fn stalled_role(&self, channel: u8) -> Option<bool> {
        let (go, ch, time) = self.record.stalled?;
        (channel == ch && now().checked_sub(time)? < MAX_AGE).then_some(go)
    }

    pub(in crate::session::wifi) fn stall(&mut self, go: bool, channel: u8) {
        self.record.stalled = Some((go, channel, now()));
        if let Err(e) = self.write() {
            eprintln!("Cannot save Wi-Fi stall: {e}");
        }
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
        let time = now();
        for Observation {
            enrolled_at,
            outcome,
            peer,
            mut profile,
            reply_confirmed,
        } in observations
        {
            // A reconnect has no pairing exchange. Retain the unambiguous
            // reply from enrollment when the same link settings work again.
            let signature = record.signature(peer, enrolled_at, profile)?;
            changed = true;
            if !matches!(outcome, Outcome::Input(_)) {
                record.rate(signature, profile, outcome, time);
                continue;
            }
            if let Some(i) = record.pending.iter().position(|w| w.signature == signature) {
                let previous = record.pending.remove(i);
                record.rate(signature, profile, outcome, time);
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
                    if !p.same_radio(profile)
                        || old.signature != record.signature(peer, enrolled_at, p)?
                    {
                        others.push(old);
                    }
                }
                others.truncate(LIMIT - 1);
                record.others = others;
                record.working = Some(Working { signature, profile });
            } else {
                let known = record.confirmed().find(|w| w.signature == signature);
                if let Some(known) = known {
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
                        record.rate(signature, profile, outcome, time);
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
        }
        if changed {
            self.write()?;
        }
        Ok(())
    }

    fn write(&self) -> io::Result<()> {
        crate::bonds::replace_state_file(&self.path, |f| {
            Ok(serde_json::to_writer(f, &self.record)?)
        })?;
        File::open(self.path.parent().unwrap())?.sync_all()?;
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
            play: Default::default(),
            go: true,
            down: true,
            channel: 36,
            tx: Tx::Uapsd,
            reply: Reply::Monitor,
        };
        let first = Observation {
            enrolled_at: None,
            outcome: Outcome::Input(0),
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
    fn re_enrollment_cannot_confirm_or_restore_previous_hints() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-reenroll-XXXXXX")?;
        let load = || Cache::load(dir.join("card.json"), [1; 32]);
        let peer = [2; 6];
        let radio = [4; 6];
        let bond = Bonds::fixture([peer]).credential(peer).unwrap();
        let enroll = |bonds: &mut Bonds| -> io::Result<_> {
            let now = Instant::now();
            bonds.invite(peer, now);
            assert!(bonds.authorize(peer, bond, now)?);
            Ok(Observation {
                enrolled_at: bonds.paired()[&peer].enrolled_at,
                peer,
                profile: Profile {
                    play: Default::default(),
                    go: false,
                    channel: 36,
                    down: true,
                    tx: Tx::Uapsd,
                    reply: Reply::Monitor,
                },
                reply_confirmed: true,
                outcome: Outcome::Input(100),
            })
        };
        let mut bonds = Bonds::load(&dir, radio)?;
        let first = enroll(&mut bonds)?;
        load().store(vec![first, first])?;
        assert_eq!(
            load().profiles(&Bonds::load(&dir, radio)?, FULL_TX).len(),
            1
        );
        bonds.forget(peer)?;
        let second = enroll(&mut bonds)?;
        // Old observations can still be draining from the watcher.
        let failed = Observation {
            outcome: Outcome::Failed,
            ..first
        };
        load().store(vec![failed, failed, first, second])?;
        assert!(load().profiles(&bonds, FULL_TX).is_empty());
        assert!(load().cooling(&bonds).is_empty());
        load().store(vec![second])?;
        assert_eq!(load().profiles(&bonds, FULL_TX), [(peer, second.profile)]);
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
                enrolled_at: None,
                outcome: Outcome::Input(0),
                peer,
                profile: Profile {
                    play: Default::default(),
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
                let record = file.as_object_mut().unwrap();
                for key in ["others", "ratings", "stalled"] {
                    record.remove(key);
                }
                record.get_mut("working").unwrap()["profile"]
                    .as_object_mut()
                    .unwrap()
                    .remove("play");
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
            enrolled_at: None,
            outcome: Outcome::Input(0),
            peer: pads[0],
            profile: Profile {
                play: Default::default(),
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
            enrolled_at: None,
            outcome: Outcome::Input(0),
            peer: [2; 6],
            profile: Profile {
                play: Default::default(),
                go: false,
                down: false,
                channel: 36,
                tx: Tx::DriverRate,
                reply: Reply::Monitor,
            },
            reply_confirmed: true,
        };
        let b = Observation {
            enrolled_at: None,
            outcome: Outcome::Input(0),
            peer: [4; 6],
            profile: Profile {
                play: Default::default(),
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
    fn calibration_needs_its_own_reconnect_and_never_migrates_to_driver_queues() -> io::Result<()> {
        use crate::session::wifi::calibration::{Pace, Play};
        let dir = nix::unistd::mkdtemp("/tmp/xax-pacing-XXXXXX")?;
        let load = || Cache::load(dir.join("card.json"), [1; 32]);
        let peer = [2; 6];
        let bonds = Bonds::fixture([peer]);
        let first = Observation {
            enrolled_at: None,
            peer,
            profile: Profile {
                play: Play::default(),
                go: false,
                channel: 36,
                down: true,
                tx: Tx::Fixed,
                reply: Reply::Ap,
            },
            reply_confirmed: false,
            outcome: Outcome::Input(650),
        };
        let play = Play {
            pace: Pace::Short,
            driver_rate: Some(true),
        };
        let changed = Observation {
            profile: Profile {
                play,
                ..first.profile
            },
            ..first
        };
        load().store(vec![first, first, changed])?;
        assert_eq!(load().profiles(&bonds, FULL_TX), [(peer, first.profile)]);
        load().store(vec![changed])?;
        let profiles = load().profiles(&bonds, FULL_TX);
        assert_eq!(profiles, [(peer, changed.profile)]);
        let a = super::super::Adaptive::new(Mode::Dedicated(None), FULL_TX, false, true, profiles);
        assert_eq!(a.play(peer, 36, Tx::Fixed), play);
        assert_eq!(a.play(peer, 36, Tx::Uapsd), Play::default());
        assert_eq!(a.play(peer, 36, Tx::DriverRate), Play::default());
        assert_eq!(a.play([4; 6], 36, Tx::Fixed), Play::default());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn scoring_prefers_fast_stable_links_and_only_cools_repeated_failures() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-scoring-XXXXXX")?;
        let load = || Cache::load(dir.join("card.json"), [1; 32]);
        let peer = [2; 6];
        let bonds = Bonds::fixture([peer]);
        let a = Observation {
            enrolled_at: None,
            peer,
            profile: Profile {
                play: Default::default(),
                go: true,
                channel: 36,
                down: true,
                tx: Tx::Fixed,
                reply: Reply::Ap,
            },
            reply_confirmed: false,
            outcome: Outcome::Input(600),
        };
        let b = Observation {
            profile: Profile {
                go: false,
                ..a.profile
            },
            outcome: Outcome::Input(4100),
            ..a
        };
        let failed = Observation {
            enrolled_at: None,
            outcome: Outcome::Failed,
            ..a
        };
        let healthy = Observation {
            enrolled_at: None,
            outcome: Outcome::Quality(true),
            ..b
        };
        load().store(vec![a, a, b, b])?;
        assert_eq!(load().profiles(&bonds, FULL_TX)[0].1, a.profile);
        load().store(vec![healthy])?;
        assert_eq!(load().profiles(&bonds, FULL_TX)[0].1, b.profile);
        load().store(vec![failed])?;
        assert!(load().cooling(&bonds).is_empty());
        load().store(vec![failed])?;
        let mut cache = load();
        assert_eq!(cache.profiles(&bonds, FULL_TX), [(peer, b.profile)]);
        assert!(cache.cooling(&Bonds::fixture([[4; 6]])).is_empty());
        let radio = super::super::Adaptive::new(Mode::Dedicated(None), FULL_TX, true, true, [])
            .with_cooling(cache.cooling(&bonds));
        assert_eq!(radio.select(peer, 36), Tx::DriverRate);
        assert_eq!(radio.select(peer, 1), Tx::Fixed);
        assert_eq!(radio.select([4; 6], 36), Tx::Fixed);
        let mut expired = cache.cooling(&bonds);
        expired[0].2 = Instant::now();
        assert_eq!(radio.with_cooling(expired).select(peer, 36), Tx::Fixed);
        cache.record.ratings[0].updated -= COOLDOWN;
        assert!(cache.cooling(&bonds).is_empty());
        cache.stall(true, 36);
        assert_eq!(load().stalled_role(36), Some(true));
        assert_eq!(load().stalled_role(1), None);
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
        let previous = r#"{"new_station":true,"ap_uapsd":true,"basic_rates":[true,true],"stereo_rates":[true,true]}"#;
        let legacy: hardware::TxCapabilities = serde_json::from_str(previous)?;
        assert!(!legacy.stereo_18_5ghz);
        assert!(!legacy.stereo_36_5ghz);
        assert!(!legacy.stereo_54_5ghz);
        assert_eq!(serde_json::to_string(&legacy)?, previous);
        assert_eq!(fingerprint(&dir, legacy), Some(initial));
        assert_eq!(
            radio_fingerprint(&dir, legacy, false),
            radio_fingerprint(&dir, FULL_TX, false)
        );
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
