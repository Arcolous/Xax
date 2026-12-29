// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// Only the interface watcher writes scores. No audio, network identifiers
// or controller identities are stored.
use super::{CLEAN, POOR, Score};
use crate::session::wifi::{Bonds, Mac, Mode, Plan, adaptive, interface::CHANNELS};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_BYTES: u64 = 4096;
const DAY: u64 = 24 * 60 * 60;
const MARGIN: u16 = 25; // hundredths of a percentage point

pub(super) fn time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Rating {
    channel: u8,
    score: Score,
    updated: u64,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(in crate::session::wifi) struct History(Vec<Rating>);

impl History {
    pub(super) fn score(&self, channel: u8, now: u64) -> Option<Score> {
        self.0
            .iter()
            .find(|r| {
                r.channel == channel && now.checked_sub(r.updated).is_some_and(|age| age < DAY)
            })
            .map(|r| r.score)
    }

    pub(super) fn update(&mut self, channel: u8, score: Score, now: u64) -> bool {
        let mut write = true;
        if let Some(old) = self.0.iter().find(|r| r.channel == channel) {
            let class = |s: Score| (s.loss <= CLEAN, s.loss >= POOR, s.feedback);
            write = class(old.score) != class(score)
                || old.score.loss.abs_diff(score.loss) >= MARGIN
                || now.checked_sub(old.updated).is_none_or(|age| age >= 900);
        }
        if write {
            self.0.retain(|r| r.channel != channel);
            self.0.push(Rating {
                channel,
                score,
                updated: now,
            });
        }
        write
    }

    // A healthy channel wins ties. Prefer verified improvements to guesses.
    // Only sustained trouble warrants trying a channel with no history.
    pub(super) fn choose(
        &self,
        current: u8,
        alternatives: impl Iterator<Item = u8>,
        now: u64,
        busy: &[u16; CHANNELS.len()],
    ) -> Option<u8> {
        let prior = self.score(current, now)?;
        if prior.loss <= CLEAN {
            return None;
        }
        alternatives
            .filter_map(|ch| {
                let index = CHANNELS.iter().position(|&v| v == ch)?;
                let key = match self.score(ch, now) {
                    Some(s) if s.loss + MARGIN <= prior.loss => {
                        (if s.loss < POOR { 0 } else { 2 }, s.loss, !s.feedback)
                    }
                    None if prior.loss >= POOR => (1, busy[index], false),
                    _ => return None,
                };
                Some((ch, key))
            })
            .min_by_key(|&(_, key)| key)
            .map(|(ch, _)| ch)
    }
}

pub(in crate::session::wifi) struct Store {
    path: PathBuf,
    hardware: [u8; 32],
}

impl Store {
    pub(super) fn open(plan: &Plan, bonds: &Bonds, native: Mac) -> Option<Self> {
        let extension = match plan.mode {
            // A shared session can become independent without restarting.
            // Only the disconnected phase uses or updates this file.
            Mode::Independent | Mode::Share => "audio-independent.json",
            Mode::Dedicated(None) => "audio-dedicated.json",
            _ => return None,
        };
        let device = PathBuf::from(format!("/sys/class/ieee80211/phy{}/device", plan.phy));
        let hardware = adaptive::radio_fingerprint(&device, plan.tx, false)?;
        Some(Self {
            path: bonds.channel_path(native).with_extension(extension),
            hardware,
        })
    }

    pub(super) fn load(&self) -> io::Result<History> {
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&self.path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let (hardware, history): ([u8; 32], History) =
            serde_json::from_reader(file.take(MAX_BYTES + 1))?;
        if hardware != self.hardware {
            return Ok(History::default());
        }
        if history.0.len() > CHANNELS.len()
            || history.0.iter().enumerate().any(|(i, r)| {
                !CHANNELS.contains(&r.channel)
                    || r.score.loss > 10_000
                    || history.0[..i].iter().any(|prev| prev.channel == r.channel)
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(history)
    }

    pub(in crate::session::wifi) fn save(&self, history: History) -> io::Result<()> {
        crate::bonds::replace_state_file(&self.path, |file| {
            Ok(serde_json::to_writer(file, &(self.hardware, history))?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };

    #[test]
    fn ratings_are_bounded_private_and_specific_to_the_radio() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-audio-{}", crate::hex(&salt)));
        fs::create_dir(&dir)?;
        let mut store = Store {
            path: dir.join("card.audio-independent.json"),
            hardware: [1; 32],
        };
        let mut history = History::default();
        let now = time();
        let clean = Score {
            loss: 12,
            feedback: true,
        };
        assert!(history.update(36, clean, now));
        assert!(!history.update(36, clean, now + 30));
        assert!(history.update(
            44,
            Score {
                loss: 207,
                feedback: false
            },
            now
        ));
        store.save(history)?;
        assert_eq!(fs::metadata(&store.path)?.mode() & 0o777, 0o600);
        let loaded = store.load()?;
        assert_eq!(loaded.score(36, now).unwrap().loss, 12);
        assert!(loaded.score(36, now + DAY).is_none());
        assert!(loaded.score(36, now - 1).is_none());
        store.hardware = [2; 32];
        assert!(store.load()?.0.is_empty());
        store.hardware = [1; 32];
        let row = loaded.0[0];
        for invalid in [
            vec![row; 2],
            vec![Rating { channel: 52, ..row }],
            vec![Rating {
                score: Score {
                    loss: 10_001,
                    ..clean
                },
                ..row
            }],
        ] {
            store.save(History(invalid))?;
            assert!(store.load().is_err());
        }
        fs::write(&store.path, vec![b' '; MAX_BYTES as usize + 1])?;
        assert!(store.load().is_err());
        fs::rename(&store.path, dir.join("other"))?;
        symlink("other", &store.path)?;
        assert!(store.load().is_err());
        fs::remove_dir_all(dir)
    }
}
