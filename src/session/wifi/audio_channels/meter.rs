// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::{CLEAN, POOR, Score};
use crate::{session::MAX_SLOTS, status::AudioDelivery};
use std::time::Instant;

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    periods: u64,
    dropped: u64,
    submitted: u64,
    failed: u64,
    reported: u64,
}

impl Counts {
    fn between(a: AudioDelivery, b: AudioDelivery) -> Option<Self> {
        // A frame-size refusal cannot be repaired by a different channel.
        if b.oversized != a.oversized {
            return None;
        }
        let submitted = b.submitted.checked_sub(a.submitted)?;
        let dropped = b.dropped().checked_sub(a.dropped())?;
        let failed = b.stereo_unacked.checked_sub(a.stereo_unacked)?;
        Some(Self {
            periods: submitted + dropped,
            submitted,
            dropped,
            failed,
            reported: failed + b.stereo_acked.checked_sub(a.stereo_acked)?,
        })
    }

    // A shared sample without reliable TX feedback cannot establish
    // that its over-the-air delivery was better. Compare local losses only.
    pub(super) fn comparable_loss(self, shared: Score) -> u16 {
        if shared.feedback {
            self.score().loss
        } else {
            (self.dropped * 10_000 / self.periods) as u16
        }
    }

    fn score(self) -> Score {
        // Never count missing or late status reports as radio failures.
        // Some drivers only provide local queue statistics.
        let feedback = self.submitted > 0 && self.reported * 100 >= self.submitted * 98;
        let local = self.dropped * 10_000 / self.periods;
        // With incomplete coverage, explicit failures still give a lower
        // bound. Do not extrapolate from the subset that got a report.
        let failed = self.failed * 10_000 / self.submitted.max(self.reported).max(1);
        Score {
            loss: local.max(failed).min(10_000) as u16,
            feedback,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Stream {
    previous: Option<(Instant, AudioDelivery)>,
    total: Counts,
    affected: u16,
}

impl Stream {
    fn clear(&mut self) {
        self.total = Counts::default();
        self.affected = 0;
    }

    fn sample(&mut self, associated: Instant, audio: AudioDelivery) -> Option<Counts> {
        let interval = self
            .previous
            .replace((associated, audio))
            .filter(|(start, _)| *start == associated)
            .and_then(|(_, prior)| Counts::between(prior, audio));
        // Normal 8 ms playback generates about 625 periods per health window.
        // Exclude a paused stream, setup tail or discontinuous counters.
        let Some(c) = interval.filter(|c| (400..=800).contains(&c.periods)) else {
            self.clear();
            return None;
        };
        self.total.periods += c.periods;
        self.total.submitted += c.submitted;
        self.total.dropped += c.dropped;
        self.total.failed += c.failed;
        self.total.reported += c.reported;
        self.affected = self
            .affected
            .saturating_add(u16::from(c.score().loss > CLEAN));
        Some(c)
    }
}

#[derive(Default)]
pub(super) struct Meter {
    streams: [Stream; MAX_SLOTS as usize],
}

impl Meter {
    pub(super) fn sample(
        &mut self,
        streams: impl Iterator<Item = (u8, Instant, AudioDelivery)>,
    ) -> Option<Score> {
        self.sample_with(streams, |_, _| {})
    }

    pub(super) fn sample_with(
        &mut self,
        streams: impl Iterator<Item = (u8, Instant, AudioDelivery)>,
        mut window: impl FnMut(usize, Counts),
    ) -> Option<Score> {
        let mut present = [false; MAX_SLOTS as usize];
        for (slot, associated, audio) in streams {
            let i = usize::from(slot - 1);
            present[i] = true;
            if let Some(counts) = self.streams[i].sample(associated, audio) {
                window(i, counts);
            }
        }
        let mut worst = Score {
            loss: 0,
            feedback: true,
        };
        let mut ready = false;
        let mut complete = true;
        for (s, active) in self.streams.iter_mut().zip(present) {
            if !active {
                *s = Stream::default();
            }
            if s.total.periods == 0 {
                continue;
            }
            let score = s.total.score();
            // About a minute of continuous playback per headset. When
            // acknowledgments are unavailable, take twice as long to promote.
            let needed = if !score.feedback && score.loss < POOR {
                15_000
            } else {
                7_500
            };
            if s.total.periods < needed {
                complete = false;
                continue;
            }
            // A single burst, however large, cannot start exploration.
            if score.loss > CLEAN && s.affected < 3 {
                s.clear();
                complete = false;
                continue;
            }
            ready = true;
            worst.loss = worst.loss.max(score.loss);
            worst.feedback &= score.feedback;
        }
        // Promotion requires a complete measurement for every headset.
        // Record sustained trouble immediately, before a departing pad
        // can lose its evidence while a second one waits for feedback.
        if !ready || (!complete && worst.loss <= CLEAN) {
            return None;
        }
        for stream in &mut self.streams {
            stream.clear();
        }
        Some(worst)
    }
}
