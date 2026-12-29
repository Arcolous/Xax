// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Opt-in measurements of host replies after verified input. Nothing
//! here sends a probe, changes delivery ownership or tunes a live radio.
use super::{adaptive::Tx, frames, peer::EMPTY_INTERVAL};
use crate::wire::Mac;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Pace {
    Short,
    #[default]
    Normal,
    Long,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Play {
    pub pace: Pace,
    // None follows the setup policy, including late fallback decisions.
    pub driver_rate: Option<bool>,
}

impl Play {
    pub fn interval(self) -> Duration {
        match self.pace {
            Pace::Short => Duration::from_millis(30),
            Pace::Normal => EMPTY_INTERVAL,
            Pace::Long => Duration::from_millis(94),
        }
    }

    pub fn valid(self, tx: Tx) -> bool {
        match tx {
            Tx::Uapsd => self == Self::default(),
            Tx::Fixed => self.driver_rate != Some(false),
            Tx::DriverRate => self.driver_rate != Some(true),
        }
    }
}

// Both calibration and live timing require an exact local QoS null.
pub(super) fn empty_status(packet: &[u8], ap: Mac) -> Option<(Mac, u16, bool, Option<u8>)> {
    let &[0, _, lo, hi] = packet.first_chunk()? else {
        return None;
    };
    let (rt, data) = packet.split_at_checked(u16::from_le_bytes([lo, hi]) as usize)?;
    let meta = frames::radiotap(rt).ok()?;
    let (ack, retries) = meta.tx?;
    let data = if meta.flags & 0x10 != 0 {
        data.split_last_chunk::<4>()?.0
    } else {
        data
    };
    if data.len() != 26
        || data[..2] != [0xc8, 2]
        || data[10..16] != ap
        || data[16..22] != ap
        || data[24..] != [0, 0]
    {
        return None;
    }
    let seq = u16::from_le_bytes([data[22], data[23]]);
    Some((data[4..10].try_into().ok()?, seq, ack, retries))
}

// Only allocated by the guided comparison. Count unambiguous local TX
// reports once, within the window that submitted the matching empty reply.
#[derive(Default)]
pub(super) struct Meter {
    last: Option<Instant>,
    gaps: Vec<u32>,
    sent: u32,
    pending: Vec<u16>,
    ack: u32,
    missed: u32,
    refused: bool,
    active: bool,
    delay: Option<u64>,
}

impl Meter {
    pub fn new() -> Box<Self> {
        Box::new(Self {
            gaps: Vec::with_capacity(1024),
            pending: Vec::with_capacity(160),
            ..Default::default()
        })
    }

    pub fn wake(&mut self, now: Instant) {
        if let Some(last) = self.last.replace(now) {
            if self.gaps.len() < 1024 {
                self.gaps.push(
                    now.saturating_duration_since(last)
                        .as_micros()
                        .min(u32::MAX as u128) as u32,
                );
            } else {
                self.refused = true;
            }
        }
    }

    pub fn empty(&mut self, sequence: u16, submitted: bool) {
        if !submitted || self.pending.len() == 160 {
            self.refused = true;
        } else {
            self.pending.push(sequence);
            self.sent += 1;
        }
    }

    pub fn status(&mut self, packet: &[u8], ap: Mac, peer: Mac) -> Option<()> {
        let (recipient, seq, ack, _) = empty_status(packet, ap)?;
        if recipient != peer {
            return None;
        }
        let i = self.pending.iter().position(|&s| s == seq)?;
        self.pending.swap_remove(i);
        if ack {
            self.ack += 1;
        } else {
            self.missed += 1;
        }
        Some(())
    }

    pub fn motion(&mut self, active: bool, delay: Option<u64>) {
        self.active |= active;
        self.delay = self.delay.max(delay);
    }

    pub fn finish(mut self, play: Play, reports: u64) -> Sample {
        self.gaps.sort_unstable();
        let count = self.gaps.len();
        Sample {
            play,
            reports,
            intervals: count,
            p95_us: self
                .gaps
                .get((count * 95).div_ceil(100).saturating_sub(1))
                .copied()
                .unwrap_or(0),
            max_us: self.gaps.last().copied().unwrap_or(0),
            delay_us: self.delay,
            active: self.active,
            sent: self.sent,
            ack: self.ack,
            missed: self.missed,
            refused: self.refused,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(super) struct Sample {
    pub play: Play,
    pub reports: u64,
    pub intervals: usize,
    pub p95_us: u32,
    pub max_us: u32,
    pub delay_us: Option<u64>,
    pub sent: u32,
    pub ack: u32,
    pub missed: u32,
    pub refused: bool,
    pub active: bool,
}

impl Sample {
    pub fn usable(self) -> bool {
        self.active
            && !self.refused
            && self.sent >= 16
            && self.intervals >= 160
            && self.reports >= 80
            && self.delay_us.is_some_and(|delay| delay < 10_000)
            && self.p95_us != 0
            && self.max_us < 250_000
    }

    // Apply the same stability checks to the fresh reconnect. A faster
    // p95 cannot compensate for a drop in reports or missed replies.
    pub fn consistent_with(self, best: Self) -> bool {
        if !self.usable()
            || !best.usable()
            || self.intervals * 10 < best.intervals * 9
            || self.reports.saturating_mul(10) < best.reports.saturating_mul(8)
            || self.max_us > best.max_us + 8_000
        {
            return false;
        }
        // Missing TX status remains unknown. With substantial coverage,
        // refuse an increase in missed ACK ratio of over five points.
        let ours = self.ack + self.missed;
        let theirs = best.ack + best.missed;
        if ours >= 16
            && theirs >= 16
            && self.missed * theirs * 20 > best.missed * ours * 20 + ours * theirs
        {
            return false;
        }
        self.p95_us * 10 <= best.p95_us * 11
    }

    fn improves(self, best: Self) -> bool {
        self.consistent_with(best)
            && (self.p95_us * 10 <= best.p95_us * 9
                || (self.p95_us <= best.p95_us && self.max_us + 8_000 <= best.max_us))
    }
}

/// One baseline, two intervals, then the other rate at the best interval.
/// A change must repeat its improvement before we even try a reconnect.
pub(super) struct Sweep {
    pub start: Instant,
    pub reports: u64,
    setup_rate: bool,
    baseline: Option<Sample>,
    best: Option<Sample>,
    checking: bool,
    reconnect: bool,
}

#[derive(Debug, PartialEq)]
pub(super) enum Next {
    Measure(Play),
    Verified,
    Default,
}

impl Sweep {
    pub fn new(now: Instant, reports: u64, setup_rate: bool, reconnect: bool) -> Self {
        Self {
            start: now,
            reports,
            setup_rate,
            baseline: None,
            best: None,
            checking: false,
            reconnect,
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= Duration::from_secs(4)
    }

    pub fn advance(&mut self, sample: Sample) -> Next {
        if self.reconnect {
            return if sample.usable() {
                Next::Verified
            } else {
                Next::Default
            };
        }
        let Some(base) = self.baseline else {
            if !sample.usable() {
                return Next::Default;
            }
            self.baseline = Some(sample);
            return Next::Measure(Play {
                pace: Pace::Short,
                driver_rate: None,
            });
        };
        if self.checking {
            return if sample.improves(base) {
                Next::Verified
            } else {
                Next::Default
            };
        }
        if sample.improves(base) && self.best.is_none_or(|best| sample.improves(best)) {
            self.best = Some(sample);
        }
        if sample.play.driver_rate.is_none() {
            return Next::Measure(match sample.play.pace {
                Pace::Short => Play {
                    pace: Pace::Long,
                    driver_rate: None,
                },
                _ => Play {
                    pace: self.best.unwrap_or(base).play.pace,
                    driver_rate: Some(!self.setup_rate),
                },
            });
        }
        self.checking = true;
        self.best
            .map_or(Next::Default, |best| Next::Measure(best.play))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire;

    fn sample(play: Play, p95_us: u32) -> Sample {
        Sample {
            play,
            reports: 450,
            intervals: 490,
            p95_us,
            max_us: 36_000,
            active: true,
            delay_us: Some(500),
            sent: 60,
            ..Sample::default()
        }
    }

    #[test]
    fn only_exact_empty_reply_status_counts_once_per_window() {
        let ap = [2; 6];
        let peer = [4; 6];
        let mut m = Meter::new();
        let mut packet = vec![0, 0, 10, 0, 0, 0x80, 0, 0, 0, 0];
        packet.extend(wire::frame(0x02c8, ap, peer, &[0, 0]));
        assert!(m.status(&packet, ap, peer).is_none());
        m.empty(0, true);
        assert!(m.status(&packet, ap, ap).is_none());
        packet[8] = 0x30; // outgoing injection, not an ACK
        assert!(m.status(&packet, ap, peer).is_none());
        packet[8] = 1;
        assert!(m.status(&packet, ap, peer).is_some());
        assert!(m.status(&packet, ap, peer).is_none());
        m.empty(16, true);
        packet[8] = 0;
        assert!(m.status(&packet, ap, peer).is_none());
        packet[32] = 16;
        assert!(m.status(&packet, ap, peer).is_some());
        let s = m.finish(Play::default(), 0);
        assert_eq!((s.sent, s.ack, s.missed), (2, 1, 1));
    }

    #[test]
    fn samples_need_motion_and_reject_host_delay_or_worse_delivery() {
        let normal = Play::default();
        let base = Sample {
            ack: 60,
            ..sample(normal, 12_000)
        };
        let fast = sample(normal, 9_000);
        assert!(fast.consistent_with(base));
        assert!(!base.consistent_with(fast));
        assert!(fast.improves(base)); // no TX status is neutral
        for bad in [
            Sample {
                refused: true,
                ..fast
            },
            Sample {
                delay_us: Some(10_000),
                ..fast
            },
            Sample {
                delay_us: None,
                ..fast
            },
            Sample {
                active: false,
                ..fast
            },
            Sample {
                max_us: 50_000,
                ..fast
            },
            Sample {
                reports: 350,
                ..fast
            },
            Sample {
                intervals: 400,
                ..fast
            },
            Sample {
                ack: 56,
                missed: 4,
                ..fast
            },
            Sample {
                p95_us: 11_000,
                ..fast
            },
        ] {
            assert!(!bad.improves(base));
        }
        let mut m = Meter::new();
        let mut now = Instant::now();
        for i in 0..=200 {
            m.wake(now);
            now += Duration::from_millis(if i < 190 { 8 } else { 12 });
        }
        let s = m.finish(normal, 190);
        assert_eq!((s.intervals, s.p95_us, s.max_us), (200, 8000, 12000));
    }

    #[test]
    fn sweep_changes_one_variable_and_requires_repeated_improvement() {
        let now = Instant::now();
        let short = Play {
            pace: Pace::Short,
            driver_rate: None,
        };
        let long = Play {
            pace: Pace::Long,
            driver_rate: None,
        };
        let alternate = Play {
            driver_rate: Some(true),
            ..short
        };
        for repeat in [true, false] {
            let mut sweep = Sweep::new(now, 42, false, false);
            assert!(!sweep.due(now + Duration::from_millis(3999)));
            assert!(sweep.due(now + Duration::from_secs(4)));
            assert_eq!(
                sweep.advance(sample(Play::default(), 14_000)),
                Next::Measure(short)
            );
            assert_eq!(sweep.advance(sample(short, 11_000)), Next::Measure(long));
            assert_eq!(
                sweep.advance(sample(long, 12_000)),
                Next::Measure(alternate)
            );
            assert_eq!(
                sweep.advance(sample(alternate, 9_000)),
                Next::Measure(alternate)
            );
            assert_eq!(
                sweep.advance(sample(alternate, if repeat { 9500 } else { 14_000 })),
                if repeat {
                    Next::Verified
                } else {
                    Next::Default
                }
            );
        }
        let mut sweep = Sweep::new(now, 0, true, false);
        assert_eq!(sweep.advance(Sample::default()), Next::Default);
        let mut reconnect = Sweep::new(now, 0, true, true);
        assert_eq!(reconnect.advance(Sample::default()), Next::Default);
        assert_eq!(reconnect.advance(sample(short, 10_000)), Next::Verified);
        assert!(!alternate.valid(Tx::Uapsd));
        assert!(!alternate.valid(Tx::DriverRate));
        assert!(alternate.valid(Tx::Fixed));
    }
}
