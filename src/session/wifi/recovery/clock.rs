// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Timings are scoped to this radio's current association. A monitor
//! completion includes driver scheduling, so use it as a starting estimate.
//! Success is established only by subsequent fresh gamepad reports.
use std::time::{Duration, Instant};

#[derive(Default)]
struct Samples {
    values: [u32; 9],
    len: usize,
    next: usize,
}

impl Samples {
    fn add(&mut self, us: u32) {
        self.values[self.next] = us;
        self.next = (self.next + 1) % self.values.len();
        self.len = (self.len + 1).min(self.values.len());
    }

    fn median(&self, minimum: usize) -> Option<u32> {
        if self.len < minimum {
            return None;
        }
        let mut values = self.values;
        let (_, center, _) = values[..self.len].select_nth_unstable((self.len - 1) / 2);
        Some(*center)
    }
}

#[derive(Default)]
pub(super) struct Clock {
    wakes: Samples,
    reports: Samples,
    slow: Samples,
    completions: Samples,
    pending: Option<(u16, Instant)>,
    regular: u8,
}

impl Clock {
    pub fn period(&self) -> Option<u32> {
        self.reports.median(3).or_else(|| self.wakes.median(3))
    }

    // Revoke a stored clock only on a cluster of fresh single-step
    // reports. Setup polls and isolated scheduling jitter are insufficient.
    pub fn changed(&self, expected: u32) -> bool {
        let Some(period) = self.reports.median(5) else {
            return false;
        };
        period.abs_diff(expected) > expected / 5
            && self.reports.values[..self.reports.len]
                .iter()
                .filter(|&&us| us.abs_diff(period) <= period / 8)
                .count()
                >= 5
    }

    // Bootstrap from rapid polls even during setup. A single accepted
    // primary report per sequence step is the better clock during play.
    pub fn wake(&mut self, gap: Duration) {
        if self.slow_gap(gap) {
            self.slow.add(gap.as_micros() as u32);
            self.regular = 0;
        } else if Self::plausible(gap) {
            self.wakes.add(gap.as_micros() as u32);
            self.regular = self.regular.saturating_add(1);
            if self.regular == 4 {
                self.slow = Samples::default();
            }
        }
    }

    fn plausible(gap: Duration) -> bool {
        // Sanity limits for a controller clock. Exclude bursts, long
        // radio absences and idle polling from the fast period estimate.
        (Duration::from_millis(2)..Duration::from_millis(20)).contains(&gap)
    }

    pub fn report(&mut self, gap: Duration, advance: u8) {
        if advance == 1 && Self::plausible(gap) {
            self.reports.add(gap.as_micros() as u32);
        } else if (6..=10).contains(&advance) && self.period().is_none() {
            let interval = gap / u32::from(advance);
            if Self::plausible(interval) {
                self.reports.add(interval.as_micros() as u32);
            }
        }
    }

    pub fn fast_gap(&self, gap: Duration) -> bool {
        self.period().is_some_and(|us| {
            let cycle = u128::from(us);
            (cycle * 3 / 4..=cycle * 5 / 4).contains(&gap.as_micros())
        })
    }

    pub fn slow_gap(&self, gap: Duration) -> bool {
        self.period().is_some_and(|us| {
            let cycle = u128::from(us);
            (cycle * 6..=cycle * 10).contains(&gap.as_micros())
        })
    }

    pub fn slow_period(&self, gap: Duration) -> Option<u32> {
        if self.slow_gap(gap) {
            return Some(self.slow.median(1).unwrap_or(gap.as_micros() as u32));
        }
        // A missed poll can leave two slow intervals between real wakes.
        // Require an established slow clock. Never add the doubled gap as
        // a sample or allow a timer to predict a wake on its own.
        let slow = self.slow.median(3)?;
        let tolerance = u128::from(self.period()? / 2);
        (gap.as_micros().abs_diff(u128::from(slow) * 2) <= tolerance).then_some(slow)
    }

    // Measure the slow clock while there is no input. Require a real fast
    // report history and several similar slow polls. A single long gap or
    // an irregular scan burst does not supply a clock.
    pub fn idle_period(&self) -> Option<u32> {
        let period = self.slow.median(3)?;
        let cycle = self.reports.median(3)?;
        let matching = self.slow.values[..self.slow.len]
            .iter()
            .filter(|&&us| us.abs_diff(period) <= cycle / 2)
            .count();
        (matching >= 3 && self.slow_gap(Duration::from_micros(period.into()))).then_some(period)
    }

    pub fn sent(&mut self, sequence: u16, at: Instant) {
        // An older completion after a newer empty submission is ambiguous.
        self.pending = Some((sequence, at));
    }

    pub fn status(&mut self, sequence: u16, success: bool, now: Instant) {
        let Some((_, at)) = self.pending.take_if(|(s, _)| *s == sequence) else {
            return;
        };
        let us = now.saturating_duration_since(at).as_micros();
        if success && us > 0 && self.period().is_some_and(|p| us < u128::from(p)) {
            self.completions.add(us as u32);
        }
    }

    pub fn completion(&self) -> Option<u32> {
        self.completions.median(5)
    }

    // A slow local status can also be a scheduling outlier. Require a
    // cluster of completions in the latter half of a measured cycle.
    pub fn late(&self) -> bool {
        let (Some(cycle), Some(center)) = (self.period(), self.completion()) else {
            return false;
        };
        let samples = &self.completions.values[..self.completions.len];
        let late = samples
            .iter()
            .filter(|&&us| (cycle / 2..cycle).contains(&us) && us.abs_diff(center) <= cycle / 8)
            .count();
        late * 4 >= samples.len() * 3
    }

    // Aim slightly inside the next receive window. The margin scales with
    // both the measured transmission time and the current report period.
    // Without local status start halfway through the measured cycle.
    pub fn lead(&self, cycle: u32) -> u32 {
        self.completion()
            .filter(|&us| us < cycle)
            .map_or(cycle / 2, |us| us - (us / 3).min(cycle / 5))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missed_slow_poll_keeps_only_an_established_period() {
        let mut clock = Clock::default();
        let ms = Duration::from_millis;
        for gap in [8, 8, 8, 65, 64] {
            clock.wake(ms(gap));
        }
        assert_eq!(clock.slow_period(ms(128)), None);
        clock.wake(ms(64));
        clock.wake(ms(128));
        assert_eq!(clock.slow_period(ms(128)), Some(64_000));
        assert_eq!(clock.slow_period(ms(144)), None);
        for _ in 0..4 {
            clock.wake(ms(8));
        }
        assert_eq!(clock.slow_period(ms(128)), None);
    }

    #[test]
    fn only_recent_matching_completions_are_samples() {
        let mut clock = Clock::default();
        let at = Instant::now();
        let us = Duration::from_micros;
        for _ in 0..12 {
            clock.wake(us(7900));
        }
        for seq in 0..10 {
            clock.sent(seq, at);
            clock.status(seq + 1, true, at + us(400));
            clock.status(seq, false, at + us(500));
            clock.status(seq, true, at + us(510));
            clock.sent(seq, at);
            clock.status(seq, true, at + us(18000));
        }
        assert_eq!(clock.completion(), None);
        for (seq, delta) in [2500, 2480, 2520, 6200, 2460].into_iter().enumerate() {
            clock.sent(seq as u16, at);
            clock.status(seq as u16, true, at + us(delta));
            clock.status(seq as u16, true, at + us(50));
        }
        assert_eq!(clock.completion(), Some(2500));
    }
}
