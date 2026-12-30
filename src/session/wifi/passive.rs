// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! History for a physical card and a network, independent of Xbox profiles.
//! The watcher writes shared measurements. Split results are recorded
//! after the watcher stops. No radio or network operations.
use super::{Bonds, Mac, audio_channels::Score};
use crate::status::ChannelQuality;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_ENTRIES: usize = 48;
const MAX_AGE: u64 = 7 * 24 * 60 * 60;
const MAX_BYTES: u64 = 24 * 1024;
const MAX_PLAYBACK_AGE: u64 = 3600;

// Keep the age of the actual playback measurement separate from passive
// input ratings and trial results. Neither can refresh an audio baseline.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Playback {
    score: Score,
    at: u64,
}

impl Playback {
    pub fn new(score: Score) -> Self {
        Self { score, at: now() }
    }

    fn recent(self, time: u64) -> Option<(Score, Duration)> {
        let age = time.checked_sub(self.at)?;
        (age < MAX_PLAYBACK_AGE && self.score.loss <= 10_000)
            .then(|| (self.score, Duration::from_secs(MAX_PLAYBACK_AGE - age)))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum SplitOutcome {
    Clean,
    // Qualified playback, but no proof the station would be better.
    Measured(u16),
    Poor,
    Refused,
    Empty,
}

// Per network and station primary. An unanswered discovery says
// nothing about playback, so it can only break ties.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Trials(Vec<(u8, SplitOutcome, u64)>);

impl Trials {
    fn empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn record(&mut self, channel: u8, result: SplitOutcome, time: u64) {
        self.0.retain(|&(ch, _, _)| ch != channel);
        self.0.insert(0, (channel, result, time));
        self.0.truncate(5);
    }

    pub fn outcome(&self, channel: u8, time: u64) -> Option<SplitOutcome> {
        self.0.iter().find_map(|&(ch, outcome, at)| {
            (ch == channel && time.checked_sub(at)? < 24 * 3600).then_some(outcome)
        })
    }

    pub fn cooling(&self, time: u64) -> bool {
        let mut poor = 0;
        for &(_, result, at) in &self.0 {
            if time.checked_sub(at).is_some_and(|age| age < 1800) {
                match result {
                    SplitOutcome::Refused => return true,
                    SplitOutcome::Poor => poor += 1,
                    _ => {}
                }
            }
        }
        poor >= 2
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    network: [u8; 16],
    channel: u8,
    quality: ChannelQuality,
    updated: u64,
    // Earlier builds understand the four named outcomes only. Give
    // scored trials a separate key so a rollback can still load all
    // shared ratings. Accept the original list when upgrading.
    #[serde(
        default,
        rename = "audio_trials",
        alias = "trials",
        skip_serializing_if = "Trials::empty"
    )]
    trials: Trials,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    playback: Option<Playback>,
}

pub(super) struct History {
    path: PathBuf,
    ssid: Vec<u8>,
    network: [u8; 16],
    entries: Vec<Entry>,
    written: Option<(u8, ChannelQuality)>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl History {
    pub fn open(radio: Mac, ssid: &[u8]) -> Option<Self> {
        Self::load(&Bonds::state_dir().ok()?, radio, ssid, now())
    }

    pub(super) fn load(dir: &Path, radio: Mac, ssid: &[u8], time: u64) -> Option<Self> {
        if !(1..=32).contains(&ssid.len()) || ssid.iter().all(|&byte| byte == 0) {
            return None;
        }
        let path = dir
            .join(crate::hex(&radio))
            .with_extension("shared-channels");
        let mut entries = match Self::read(&path) {
            Ok(rows) => rows,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                eprintln!("Ignoring unreadable shared channel history: {e}");
                Vec::new()
            }
        };
        entries.retain(|row| {
            time.checked_sub(row.updated)
                .is_some_and(|age| age < MAX_AGE)
        });
        let network = openssl::sha::sha256(ssid)[..16].try_into().unwrap();
        Some(Self {
            path,
            ssid: ssid.to_vec(),
            network,
            entries,
            written: None,
        })
    }

    fn read(path: &Path) -> io::Result<Vec<Entry>> {
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let entries: Vec<Entry> = serde_json::from_reader(file.take(MAX_BYTES))?;
        if entries.len() > MAX_ENTRIES || entries.iter().any(|e| e.trials.0.len() > 5) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(entries)
    }

    pub fn ssid(&self) -> &[u8] {
        &self.ssid
    }

    pub fn quality(&self, channel: u8) -> Option<ChannelQuality> {
        self.entries
            .iter()
            .find(|row| row.network == self.network && row.channel == channel)
            .map(|row| row.quality)
    }

    pub fn trials(&self, station: u8) -> Option<&Trials> {
        self.entries
            .iter()
            .find(|row| {
                row.network == self.network
                    && row.channel == station
                    && row.quality == ChannelQuality::Degraded
            })
            .map(|e| &e.trials)
    }

    pub fn baseline(&self, station: u8) -> Option<(Score, Duration)> {
        self.entries
            .iter()
            .find(|row| row.network == self.network && row.channel == station)?
            .playback?
            .recent(now())
    }

    pub fn remember_split(&mut self, station: u8, xbox: u8, outcome: SplitOutcome) {
        if let Some(row) = self
            .entries
            .iter_mut()
            .find(|row| row.network == self.network && row.channel == station)
        {
            row.trials.record(xbox, outcome, now());
            // A trial never refreshes or replaces the shared measurement.
            self.save();
        }
    }

    pub fn remember(&mut self, channel: u8, quality: ChannelQuality, playback: Option<Playback>) {
        if self.written == Some((channel, quality)) && playback.is_none() {
            return;
        }
        let index = self
            .entries
            .iter()
            .position(|row| row.network == self.network && row.channel == channel);
        if self.written == Some((channel, quality))
            && let Some(old) = index.and_then(|i| self.entries[i].playback)
            && let Some(new) = playback
            && new.at.checked_sub(old.at).is_some_and(|age| age < 900)
            && new.score.feedback == old.score.feedback
            && new.score.loss.abs_diff(old.score.loss) < 25
        {
            return;
        }
        self.written = Some((channel, quality));
        let time = now();
        let previous = index.map(|i| self.entries.remove(i));
        let playback = playback.or_else(|| previous.as_ref()?.playback);
        let trials = previous.map(|entry| entry.trials).unwrap_or_default();
        self.entries.retain(|row| {
            (row.network != self.network || row.channel != channel)
                && time
                    .checked_sub(row.updated)
                    .is_some_and(|age| age < MAX_AGE)
        });
        self.entries.insert(
            0,
            Entry {
                network: self.network,
                channel,
                quality,
                updated: time,
                trials,
                playback,
            },
        );
        self.entries.truncate(MAX_ENTRIES);
        self.save();
    }

    fn save(&self) {
        if let Err(e) = crate::bonds::replace_state_file(&self.path, |file| {
            serde_json::to_writer(file, &self.entries)?;
            Ok(())
        }) {
            eprintln!("Cannot save shared channel history: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::ChannelQuality::{Degraded, Stable};
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };

    #[test]
    fn shared_ratings_expire_and_never_touch_profiles_or_dedicated_hints() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-passive-{}", crate::hex(&salt)));
        let card = [0x62, 1, 2, 3, 4, 5];
        let ssid = b"private name\xff";
        let bonds = Bonds::load(&dir, card)?;
        fs::write(bonds.channel_path(card), "36\n")?;
        let load = |radio, network: &[u8], at| History::load(&dir, radio, network, at).unwrap();
        let mut history = load(card, ssid, now());
        assert!(!history.path.exists());
        assert!(history.trials(44).is_none());
        assert!(History::load(&dir, card, b"", now()).is_none());
        history.remember(44, Stable, None);
        assert!(history.trials(44).is_none());
        let meta = history.path.metadata()?;
        assert_eq!(meta.mode() & 0o777, 0o600);
        history.remember(44, Stable, None);
        assert_eq!(meta.ino(), history.path.metadata()?.ino());
        assert_eq!(load(card, ssid, now()).quality(44), Some(Stable));
        assert_eq!(load(card, b"private name", now()).quality(44), None);
        assert_eq!(load([2; 6], ssid, now()).quality(44), None);
        history.remember(44, Degraded, None);
        let shared_at = history.entries[0].updated;
        history.remember_split(44, 149, SplitOutcome::Poor);
        assert_eq!(history.entries[0].updated, shared_at);
        history.remember(44, Stable, None);
        assert!(history.trials(44).is_none());
        history.remember(44, Degraded, None);
        history.remember(1, Stable, None);
        let stored = load(card, ssid, now());
        assert_eq!(
            stored.trials(44).unwrap().outcome(149, now()),
            Some(SplitOutcome::Poor)
        );
        assert!(stored.trials(1).is_none());
        assert!(load(card, b"other", now()).trials(44).is_none());
        assert!(load([2; 6], ssid, now()).trials(44).is_none());
        assert_eq!(stored.entries.len(), 2);
        assert_eq!(stored.quality(44), Some(Degraded));
        assert_eq!(stored.quality(1), Some(Stable));
        let timestamp = stored.entries[0].updated;
        assert!(load(card, ssid, timestamp + MAX_AGE).entries.is_empty());
        assert_eq!(load(card, ssid, timestamp - 1).quality(1), None);
        let raw = fs::read_to_string(&history.path)?;
        assert!(!raw.contains("private name") && !raw.contains(&crate::hex(ssid)));
        assert!(!dir.join(crate::hex(&card)).exists());
        assert_eq!(fs::read_to_string(bonds.channel_path(card))?, "36\n");
        assert_eq!(super::super::saved::automatic(&dir, card)?, card);
        fs::write(&history.path, "broken")?;
        assert!(load(card, ssid, now()).entries.is_empty());
        fs::write(&history.path, vec![b' '; MAX_BYTES as usize + 1])?;
        assert!(History::read(&history.path).is_err());
        fs::remove_file(&history.path)?;
        symlink(bonds.channel_path(card), &history.path)?;
        assert!(History::read(&history.path).is_err());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn audio_split_migrates_old_trials_without_exposing_unknown_outcomes_to_older_builds() {
        let legacy = serde_json::json!({
            "network": [0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15],
            "channel": 149, "quality": ChannelQuality::Degraded, "updated": 97,
            "trials": [[36, "Poor", 98]]
        });
        let mut row: Entry = serde_json::from_value(legacy).unwrap();
        assert_eq!(row.trials.outcome(36, 100), Some(SplitOutcome::Poor));
        assert!(row.playback.is_none());
        row.trials.record(40, SplitOutcome::Measured(95), 100);
        let current = serde_json::to_value(row).unwrap();
        assert!(current.get("trials").is_none());
        let stored: Entry = serde_json::from_value(current).unwrap();
        assert_eq!(
            stored.trials.outcome(40, 100),
            Some(SplitOutcome::Measured(95))
        );
        assert_eq!(stored.trials.outcome(36, 100), Some(SplitOutcome::Poor));
    }

    #[test]
    fn audio_split_playback_needs_a_fresh_measurement_on_this_card_and_network() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-shared-audio-{}", crate::hex(&salt)));
        let card = [0x62, 1, 2, 3, 4, 5];
        let _bonds = Bonds::load(&dir, card)?;
        let load = |radio, network: &[u8]| History::load(&dir, radio, network, now()).unwrap();
        let mut h = load(card, b"home");
        h.remember(149, Degraded, None);
        // Previous releases did not persist numeric loss.
        assert!(!fs::read_to_string(&h.path)?.contains("playback"));
        assert_eq!(load(card, b"home").baseline(149), None);
        let score = Score {
            loss: 1486,
            feedback: false,
        };
        let baseline = Playback::new(score);
        h.remember(149, Degraded, Some(baseline));
        let meta = h.path.metadata()?;
        h.remember(149, Degraded, Some(baseline));
        assert_eq!(meta.ino(), h.path.metadata()?.ino());
        h.remember_split(149, 40, SplitOutcome::Measured(124));
        h.remember(149, Stable, None);
        h.remember(149, Degraded, None);
        let saved = load(card, b"home");
        assert_eq!(saved.baseline(149).unwrap().0, score);
        assert_eq!(
            saved.trials(149).unwrap().outcome(40, now()),
            Some(SplitOutcome::Measured(124))
        );
        assert_eq!(saved.baseline(36), None);
        assert_eq!(load([2; 6], b"home").baseline(149), None);
        assert_eq!(load(card, b"elsewhere").baseline(149), None);
        let sample = saved.entries[0].playback.unwrap();
        assert_eq!(sample.recent(baseline.at - 1), None);
        assert_eq!(sample.recent(baseline.at + MAX_PLAYBACK_AGE), None);
        assert_eq!(
            sample.recent(baseline.at + MAX_PLAYBACK_AGE - 1),
            Some((score, Duration::from_secs(1)))
        );
        let invalid = Playback::new(Score {
            loss: 10_001,
            feedback: true,
        });
        assert_eq!(invalid.recent(now()), None);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn audio_split_cools_after_a_refusal_or_two_bad_channels_and_expires_old_evidence() {
        let mut trials = Trials::default();
        trials.record(40, SplitOutcome::Poor, 100);
        trials.record(36, SplitOutcome::Empty, 101);
        assert!(!trials.cooling(102));
        trials.record(44, SplitOutcome::Poor, 105);
        assert!(trials.cooling(106));
        assert!(!trials.cooling(99));
        assert!(!trials.cooling(1900));
        assert_eq!(trials.outcome(44, 1900), Some(SplitOutcome::Poor));
        assert_eq!(trials.outcome(44, 86_505), None);
        trials.record(40, SplitOutcome::Refused, 90_000);
        assert!(trials.cooling(90_001));
        assert!(!trials.cooling(91_800));
        assert!(trials.outcome(40, 10).is_none());
    }
}
