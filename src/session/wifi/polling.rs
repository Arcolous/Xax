// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Passive measurements. The controller schedules its own wake windows.
//! An input frame can replace a null poll and must count as the same wake.
use crate::{session::diagnostics::hz, status::WifiPolling};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(10);
const INTERVALS: usize = 256;

struct Sample {
    at: Instant,
    wakes: u64,
    reports: u64,
}

#[derive(Default)]
pub(in crate::session) struct Meter {
    pub audio: crate::status::AudioDelivery,
    wakes: u64,
    last: Option<Instant>,
    gaps: VecDeque<u64>,
    history: VecDeque<Sample>,
    window_start: u64,
    window_max: Option<u64>,
}

impl Meter {
    // Called after replying, using the socket read timestamp. No allocation
    // or sorting in the steady-state input loop.
    pub fn wake(&mut self, at: Instant) {
        if self.history.is_empty() {
            return;
        }
        self.wakes += 1;
        if let Some(prev) = self.last.replace(at) {
            if self.gaps.len() == INTERVALS {
                self.gaps.pop_front();
            }
            let gap = at.saturating_duration_since(prev).as_micros() as u64;
            self.gaps.push_back(gap);
            self.window_max = self.window_max.max(Some(gap));
        }
    }

    // The non-overlapping health windows are independent of the live rolling rate.
    pub fn finish_window(&mut self) -> (u64, Option<u64>) {
        let count = self.wakes - self.window_start;
        self.window_start = self.wakes;
        (count, self.window_max.take())
    }

    // Sample cumulative counts on the existing 100 ms maintenance tick.
    // Using elapsed time keeps the rate honest after a scheduling delay.
    pub fn sample(&mut self, now: Instant, reports: u64) {
        if self.history.is_empty() {
            self.gaps.reserve(INTERVALS);
        }
        while self
            .history
            .front()
            .is_some_and(|s| now.saturating_duration_since(s.at) > WINDOW)
        {
            self.history.pop_front();
        }
        self.history.push_back(Sample {
            at: now,
            wakes: self.wakes,
            reports,
        });
    }

    // Disconnect detection follows the last wake by up to several seconds.
    // Keep that silent tail out of the last known working sample.
    pub fn before_loss(&self, reports: u64) -> Option<WifiPolling> {
        self.snapshot(self.last?, reports)
    }

    // The tray only needs the live rates, not a sorted interval history.
    pub fn rates(&self, now: Instant, reports: u64) -> Option<(Duration, f64, f64)> {
        let first = self.history.front()?;
        let window = now.checked_duration_since(first.at)?;
        if window < Duration::from_secs(1) || self.gaps.is_empty() {
            return None;
        }
        Some((
            window,
            hz(self.wakes - first.wakes, window),
            hz(reports.saturating_sub(first.reports), window),
        ))
    }

    pub fn snapshot(&self, now: Instant, reports: u64) -> Option<WifiPolling> {
        let (window, wake_hz, report_hz) = self.rates(now, reports)?;
        let mut sorted: Vec<_> = self.gaps.iter().copied().collect();
        sorted.sort_unstable();
        let intervals = sorted.len();
        Some(WifiPolling {
            window_ms: window.as_millis() as u64,
            wake_hz,
            report_hz,
            intervals,
            p50_us: sorted[(intervals - 1) / 2],
            p95_us: sorted[(95 * intervals).div_ceil(100) - 1],
            max_us: sorted[intervals - 1],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_rates_include_idle_time_and_show_missed_wakes() {
        let mut meter = Meter::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        meter.wake(start); // setup
        meter.sample(start, 9);
        assert!(meter.snapshot(at(500), 9).is_none());
        for n in 1..=1250 {
            meter.wake(at(n * 8));
            if n % 25 == 0 {
                meter.sample(at(n * 8), 9 + n);
            }
        }
        let active = meter.snapshot(at(10_000), 1259).unwrap();
        assert_eq!((active.wake_hz, active.report_hz), (125., 125.));
        assert_eq!(
            (active.intervals, active.p50_us, active.p95_us),
            (256, 8000, 8000)
        );
        for n in 1251..=2500 {
            if n != 2499 {
                meter.wake(at(n * 8));
            }
            if n % 25 == 0 {
                meter.sample(at(n * 8), 1259);
            }
        }
        let idle = meter.snapshot(at(20_000), 1259).unwrap();
        assert_eq!((idle.wake_hz, idle.report_hz), (124.9, 0.));
        assert_eq!((idle.p95_us, idle.max_us), (8000, 16000));
    }
}
