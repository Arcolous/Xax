// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// Only the interface watcher writes scores. No audio, network identifiers
// or controller identities are stored.
use super::{CLEAN, POOR, Score, Trial};
use crate::session::wifi::{
    Bonds, Mac, Mode, Plan, adaptive,
    interface::{CHANNELS, Nearby, STRONG_AP},
    passive::{SplitOutcome, Trials},
};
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
const LOSS_WINDOW: u64 = 60 * 60;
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
    // An empty first dwell breaks ties on the next reconnect. It is
    // neither a playback measurement nor evidence of a bad channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_trial: Option<u8>,
    // A quiet minute need not erase a full loss window. Do not extend
    // this timestamp on healthy measurements or discovery attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_loss: Option<u64>,
}

impl Rating {
    fn recent_loss(&self, now: u64) -> Option<u64> {
        let t = if self.score.loss >= POOR {
            self.updated
        } else {
            self.last_loss?
        };
        (self.updated <= now && now.checked_sub(t)? < LOSS_WINDOW).then_some(t)
    }
}

// Only the two complete 80 MHz groups on the Xbox channel list can
// corroborate one another without width information. 165 is separate.
pub(super) fn same_80(a: u8, b: u8) -> bool {
    matches!((a, b), (36..=48, 36..=48) | (149..=161, 149..=161))
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(in crate::session::wifi) struct History(Vec<Rating>);

impl History {
    // Keep clear of the whole station block even if the cache omits
    // channel width. A successful split on this network is stronger
    // evidence than playback with the station disconnected.
    pub(in crate::session::wifi) fn split_channel(
        &self,
        station: u8,
        channels: &[u8],
        now: u64,
        nearby: &Nearby,
        trials: &Trials,
    ) -> Option<u8> {
        let mut ranked: Vec<_> = CHANNELS
            .iter()
            .enumerate()
            .filter_map(|(i, &ch)| {
                let cost = nearby.costs[i];
                if !super::outside_station_block(station, ch)
                    || !channels.contains(&ch)
                    || nearby.shares_wide(station, ch)
                    || cost >= STRONG_AP
                    || nearby.utilization[i].is_some_and(|load| load >= 192)
                    || self.block_trouble(ch, now, nearby)
                {
                    return None;
                }
                let score = self.score(ch, now);
                let outcome = trials.outcome(ch, now);
                let recent = trials.recent_outcome(ch, now);
                if score.is_some_and(|s| s.loss > CLEAN)
                    || outcome == Some(SplitOutcome::Refused)
                    || recent == Some(SplitOutcome::Poor)
                {
                    return None;
                }
                // Current contention outranks yesterday's clean session.
                // A brief survey is a hint only. Ignore small variations and
                // never exclude a channel on driver counters alone.
                let airtime = nearby.airtime[i].map_or(1, |v| v / 16);
                let busy =
                    cost >= 3 || nearby.utilization[i].is_some_and(|v| v >= 128) || airtime >= 2;
                // A minute of heavy loss can outlast a cancelled idle move.
                // Within the same load class, try a different channel before
                // repeating it, even if that alternative failed hours ago.
                // This preference alone must never force a shared channel.
                let recent_loss = matches!(recent, Some(SplitOutcome::Measured(loss))
                    if loss >= CLEAN + super::split::MARGIN);
                let playback = match outcome {
                    Some(SplitOutcome::Clean) => (0, 0),
                    Some(SplitOutcome::Measured(loss)) => (2, loss),
                    // A bad interval can affect the whole band. Once the
                    // cooldown ends, allow new observations to break the tie.
                    Some(SplitOutcome::Poor) => (3, 0),
                    _ => (1, score.map_or(CLEAN + 1, |s| s.loss)),
                };
                // Channel 165 is legal next to the upper 80 MHz block,
                // but prefer a guard band when equally clear options exist.
                let adjacent = matches!((station, ch), (149..=161, 165) | (165, 161));
                let key = (
                    busy,
                    airtime,
                    recent_loss,
                    cost,
                    nearby.utilization[i].unwrap_or(128),
                    playback,
                    outcome == Some(SplitOutcome::Empty),
                    adjacent,
                );
                Some((ch, key))
            })
            .collect();
        // A sparse cache can leave several equally plausible channels.
        // Rotate exact ties only. Keep a stable choice during short retries.
        let best = ranked.iter().map(|&(_, key)| key).min()?;
        ranked.retain(|&(_, key)| key == best);
        Some(ranked[((now / 300) % ranked.len() as u64) as usize].0)
    }

    fn rating(&self, channel: u8, now: u64) -> Option<&Rating> {
        self.0.iter().find(|r| {
            r.channel == channel && now.checked_sub(r.updated).is_some_and(|age| age < DAY)
        })
    }

    pub(super) fn score(&self, channel: u8, now: u64) -> Option<Score> {
        self.rating(channel, now).map(|r| r.score)
    }

    pub(super) fn needs_check(&self, channel: u8, now: u64) -> bool {
        self.score(channel, now).is_some_and(|s| s.loss > CLEAN)
            || (channel >= 36
                && self
                    .0
                    .iter()
                    .any(|r| r.channel >= 36 && r.recent_loss(now).is_some()))
    }

    fn block_trouble(&self, current: u8, now: u64, nearby: &Nearby) -> bool {
        // A strong, wide signal alone says nothing about playback. With
        // no usable scan data require losses on two distinct channels.
        let mut count = 0;
        for row in &self.0 {
            if row.recent_loss(now).is_none() {
                continue;
            }
            if nearby.shares_wide(current, row.channel) {
                return true;
            }
            if same_80(current, row.channel) {
                count += 1;
            }
        }
        count >= 2
    }

    pub(super) fn unanswered(&mut self, source: u8, channel: u8) {
        if let Some(r) = self.0.iter_mut().find(|r| r.channel == source) {
            r.last_trial = Some(channel);
        }
    }

    pub(super) fn update(&mut self, channel: u8, score: Score, now: u64) {
        let previous = self.rating(channel, now);
        let latest = Rating {
            channel,
            score,
            updated: now,
            last_trial: previous
                .filter(|_| score.loss >= POOR)
                .and_then(|r| r.last_trial),
            last_loss: previous
                .filter(|_| channel >= 36 && score.loss < POOR)
                .and_then(|r| r.recent_loss(now)),
        };
        if let Some(entry) = self.0.iter_mut().find(|r| r.channel == channel) {
            *entry = latest;
        } else {
            self.0.push(latest);
        }
    }

    // Use the latest sample for decisions. Throttle only writes, relative
    // to the last full snapshot so small changes can accumulate.
    pub(super) fn needs_write(&self, queued: &Self) -> bool {
        self.0.iter().any(|new| {
            let Some(old) = queued.0.iter().find(|r| r.channel == new.channel) else {
                return true;
            };
            let class = |s: Score| (s.loss <= CLEAN, s.loss >= POOR, s.feedback);
            class(old.score) != class(new.score)
                || old.last_trial != new.last_trial
                || old.score.loss.abs_diff(new.score.loss) >= MARGIN
                || new
                    .updated
                    .checked_sub(old.updated)
                    .is_none_or(|age| age >= 900)
        })
    }

    // Keep the saved channel as the fallback. Prefer clear spectrum over
    // a previous good minute inside a block with recent sustained losses.
    pub(super) fn choose(
        &self,
        current: u8,
        alternatives: impl Iterator<Item = u8>,
        now: u64,
        nearby: &Nearby,
    ) -> Option<Trial> {
        let source = self.rating(current, now);
        let prior = source.map_or(0, |r| r.score.loss);
        let avoid_block = self.block_trouble(current, now, nearby);
        if prior <= CLEAN && !avoid_block {
            return None;
        }
        let index = |ch| CHANNELS.iter().position(|&v| v == ch);
        let crowded = prior >= POOR && nearby.costs[index(current)?] >= STRONG_AP;
        let inside = |ch| same_80(current, ch) || nearby.shares_wide(current, ch);
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Priority {
            Outside,
            OutsideUnknown,
            Proven,
            Unknown,
            Busy,
            BusyUnknown,
            Poor,
        }
        let mut ranked: Vec<_> = alternatives
            .filter_map(|ch| {
                let i = index(ch)?;
                let overlap = nearby.costs[i];
                let avoid = crowded && overlap >= STRONG_AP;
                let outside = avoid_block
                    && ch >= 36
                    && !inside(ch)
                    && overlap < STRONG_AP
                    && !self.block_trouble(ch, now, nearby);
                let key = match self.score(ch, now) {
                    Some(s) if outside && s.loss <= CLEAN => {
                        (Priority::Outside, s.loss, !s.feedback, overlap)
                    }
                    None if outside => (Priority::OutsideUnknown, 0, false, overlap),
                    Some(s) if prior > CLEAN && s.loss + MARGIN <= prior => {
                        let priority = if s.loss >= POOR {
                            Priority::Poor
                        } else if s.loss > CLEAN && avoid {
                            Priority::Busy
                        } else {
                            Priority::Proven
                        };
                        (priority, s.loss, !s.feedback, overlap)
                    }
                    None if prior >= POOR => {
                        let priority = if avoid {
                            Priority::BusyUnknown
                        } else {
                            Priority::Unknown
                        };
                        (priority, 0, false, overlap)
                    }
                    _ => return None,
                };
                // Compare advertised utilization only after audio,
                // feedback and signal overlap. Missing reports are neutral.
                Some((ch, (key, nearby.utilization[i].unwrap_or(128))))
            })
            .collect();
        ranked.sort_by_key(|&(_, key)| key);
        let &(_, (best, load)) = ranked.first()?;
        let outside = matches!(best.0, Priority::Outside | Priority::OutsideUnknown);
        let clear = |(priority, loss, _, overlap)| {
            if outside {
                return matches!(priority, Priority::Outside | Priority::OutsideUnknown);
            }
            matches!(priority, Priority::Proven | Priority::Unknown)
                && loss <= CLEAN
                && overlap < STRONG_AP
        };
        // Give the long dwell to the next equally ranked choice after
        // an unanswered attempt. Never rotate past better evidence.
        let ties = ranked
            .iter()
            .take_while(|(_, key)| *key == (best, load))
            .count();
        let rotate = (outside || prior >= POOR) && clear(best) && ties > 1;
        let mut retry_after = None;
        if rotate
            && let Some(i) = ranked[..ties]
                .iter()
                .position(|&(ch, _)| Some(ch) == source.and_then(|r| r.last_trial))
        {
            // Shorten only a repeat search among still-eligible, equally
            // ranked, unmeasured 5 GHz channels. A newly proven choice
            // retains its full discovery time even after an empty trial.
            if current >= 36 && matches!(best.0, Priority::Unknown | Priority::OutsideUnknown) {
                retry_after = Some(ranked[i].0);
            }
            ranked[..ties].rotate_left(i + 1);
        }
        // Keep the original best choice. Additional one-second stops
        // require sustained loss and no strong overlap or poor rating.
        let mut trial = Trial::new(ranked[0].0);
        if outside || prior >= POOR {
            for (ch, (key, _)) in ranked.into_iter().skip(1) {
                if clear(key) {
                    trial.others.push(ch);
                }
            }
        }
        trial.rotate_from = rotate.then_some(current);
        trial.retry_after = retry_after;
        trial.block_search = outside
            && (prior < POOR
                || self.0.iter().any(|r| {
                    r.channel != current
                        && inside(r.channel)
                        && self.rating(r.channel, now).is_some()
                }));
        if trial.block_search {
            // Keep the saved channel within five seconds of listening.
            // Remaining legal channels stay in the ordinary cyclic scan.
            trial.others.truncate(4);
        }
        Some(trial)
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
                    || r.last_loss.is_some_and(|t| t > r.updated)
                    || r.last_trial
                        .is_some_and(|ch| !CHANNELS.contains(&ch) || ch == r.channel)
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
    fn audio_channels_legacy_scores_keep_their_age_after_an_unanswered_trial() {
        let legacy = r#"[{"channel":149,"score":{"loss":560,"feedback":false},"updated":100}]"#;
        let mut history: History = serde_json::from_str(legacy).unwrap();
        assert_eq!(serde_json::to_string(&history).unwrap(), legacy);
        history.unanswered(149, 36);
        assert_eq!(history.score(149, 100 + DAY - 1).unwrap().loss, 560);
        assert!(history.score(149, 100 + DAY).is_none());
        assert!(history.score(36, 100).is_none());
        history.update(
            149,
            Score {
                loss: 0,
                feedback: true,
            },
            101,
        );
        assert!(history.0[0].last_trial.is_none());
    }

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
        history.update(36, clean, now);
        assert!(history.needs_write(&History::default()));
        let saved = history.clone();
        history.update(36, clean, now + 30);
        assert!(!history.needs_write(&saved));
        history.update(
            44,
            Score {
                loss: 207,
                feedback: false,
            },
            now + 30,
        );
        assert!(history.needs_write(&saved));
        store.save(history)?;
        assert_eq!(fs::metadata(&store.path)?.mode() & 0o777, 0o600);
        let loaded = store.load()?;
        assert_eq!(loaded.score(36, now + 30).unwrap().loss, 12);
        assert!(loaded.score(36, now + 30 + DAY).is_none());
        assert!(loaded.score(36, now + 29).is_none());
        store.hardware = [2; 32];
        assert!(store.load()?.0.is_empty());
        store.hardware = [1; 32];
        let row = loaded.0[0];
        for invalid in [
            vec![row; 2],
            vec![Rating { channel: 52, ..row }],
            vec![Rating {
                last_trial: Some(52),
                ..row
            }],
            vec![Rating {
                last_trial: Some(row.channel),
                ..row
            }],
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
