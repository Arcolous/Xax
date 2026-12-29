// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Stereo TX feedback belongs to one controller and one audio endpoint.
//! The radio's basic rate and the host's queue policy are independent.
use super::PlaybackRate;
use crate::audio::INTERVAL;
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

pub(super) const NORMAL: u32 = 3;
// Leave at least four command slots for other work.
pub(super) const RESERVE: u32 = 12;
pub(super) const JOIN_GUARD: Duration = Duration::from_millis(12);
const CLEAN_RUN: u8 = 4;

#[derive(Default)]
pub(super) struct StereoPacing {
    endpoint: u8,
    preset: bool,
    // More slots for matching delayed reports than for scheduling.
    // Wakes can still submit after feedback has stalled for 16–24 ms.
    outstanding: [Option<(u16, usize, Instant)>; 6],
    last_ack: Option<Instant>,
    successes: u8,
    late: u32,
    missed: Cell<bool>,
    assisting: bool,
    can_follow: bool,
    // Keep actual cuts separate from late but successful delivery.
    cuts: u128,
    failures: u128,
    // Consecutive successes with more than the normal queue depth waiting.
    backlog: u8,
    retry_after: Option<Instant>,
}

impl StereoPacing {
    pub(super) fn endpoint(&self) -> u8 {
        self.endpoint
    }

    pub(super) fn skipped(&self) {
        self.missed.set(true);
    }

    fn recent(&self, now: Instant, periods: u32) -> bool {
        self.last_ack
            .is_some_and(|at| now.saturating_duration_since(at) < INTERVAL * periods)
    }

    // Capacity, never a target fill level. The first real wake can
    // always send the first period, including on a newly attached jack.
    pub(super) fn active(&self, now: Instant) -> bool {
        self.assisting && self.recent(now, RESERVE)
    }

    pub(super) fn depth(&self, endpoint: u8, now: Instant) -> u32 {
        if self.endpoint == endpoint && self.active(now) {
            RESERVE
        } else {
            NORMAL
        }
    }

    pub(super) fn submitted(
        &mut self,
        endpoint: u8,
        preset: bool,
        seq: u16,
        len: usize,
        now: Instant,
    ) {
        if self.endpoint != endpoint || self.preset != preset {
            *self = Self {
                endpoint,
                preset,
                ..Self::default()
            };
        }
        self.expire(now);
        // An empty slot sorts before the oldest unreported send.
        let slot = self
            .outstanding
            .iter_mut()
            .min_by_key(|tx| tx.map(|t| t.2))
            .unwrap();
        *slot = Some((seq, len, now));
        self.can_follow = false;
    }

    fn expire(&mut self, now: Instant) {
        for tx in &mut self.outstanding {
            if tx.is_some_and(|(_, _, at)| now.saturating_duration_since(at) >= INTERVAL * 5) {
                *tx = None;
            }
        }
    }

    pub(super) fn status(
        &mut self,
        sequence: u16,
        len: usize,
        acked: bool,
        now: Instant,
        waiting: usize,
    ) -> bool {
        self.expire(now);
        let Some(tx) = self.outstanding.iter_mut().find(|tx| {
            tx.is_some_and(|(seq, bytes, at)| seq == sequence && bytes == len && now >= at)
        }) else {
            return false;
        };
        let (_, _, sent) = tx.take().unwrap();
        self.can_follow = acked;
        self.failures = (self.failures << 1) | u128::from(!acked);
        if !acked {
            // Keep newer sound on one failure. If a generic link fails
            // again before recovering, require it to qualify afresh.
            if !self.preset && self.successes < CLEAN_RUN {
                self.assisting = false;
                self.late = 0;
            }
            self.successes = 0;
            return true;
        }
        if !self.recent(now, RESERVE) {
            self.last_ack = None;
            self.successes = 0;
            self.late = 0;
            self.assisting = false;
            self.cuts = 0;
            self.failures = 0;
            self.backlog = 0;
        }
        self.backlog = if waiting > NORMAL as usize {
            self.backlog.saturating_add(1)
        } else {
            0
        };
        // Demand evidence of a missed render opportunity. A long
        // round trip on an otherwise empty queue is harmless.
        let missed = self.missed.take() && self.last_ack.is_some();
        self.cuts = (self.cuts << 1) | u128::from(missed);
        let gap = self.last_ack.is_some() && !self.recent(now, 2);
        let slow =
            missed || waiting >= 2 || (waiting != 0 && (now - sent >= INTERVAL * 3 / 2 || gap));
        self.late = (self.late << 1) | u32::from(slow);
        self.successes = self.successes.saturating_add(1);
        self.last_ack = Some(now);
        // The validated rate has a known wake deficit. On other cards
        // first observe four successes and two stalls in 32 completions.
        // Stay engaged until a full clean window and a drained queue.
        if self.preset || (self.successes >= CLEAN_RUN && self.late.count_ones() >= 2) {
            self.assisting = true;
        } else if self.late == 0 && waiting == 0 {
            self.assisting = false;
        }
        true
    }

    // A delayed submission shifts the next 8 ms boundary. While behind,
    // allow the next ACK to recover up to a quarter period of that shift.
    pub(super) fn single_gap(&self) -> Duration {
        if self.late.count_ones() >= 2 {
            INTERVAL * 3 / 4
        } else {
            INTERVAL
        }
    }

    // Successful catch-up hides the queue pressure. Keep listening for
    // missed real wakes so that recovery doesn't continually switch off.
    pub(super) fn wake(&mut self, gap: Duration) {
        if self.assisting && gap >= INTERVAL * 3 / 2 {
            self.late |= 1;
        }
    }

    pub(super) fn busy(&self, now: Instant) -> bool {
        self.active(now) && self.late.count_ones() >= 8
    }

    // Optional rates only apply on the measured 5 GHz path. An isolated
    // explicit failure with spare airtime can benefit from more protection.
    // A queue running out of airtime needs the opposite. Absent reports
    // are never evidence of either condition.
    pub(super) fn rate(
        &mut self,
        now: Instant,
        current: PlaybackRate,
        allow_lower: bool,
        signal: Option<i8>,
    ) -> PlaybackRate {
        use PlaybackRate::{Higher, Lower, Normal};
        let live = self.preset && self.active(now) && self.recent(now, 5);
        let stop = match current {
            Normal => {
                if !live || self.retry_after.is_some_and(|until| now < until) {
                    return Normal;
                }
                if allow_lower
                    && self.successes >= 32
                    && self.failures.count_ones() == 1
                    && self.cuts == 0
                    && self.late & 1 == 0
                {
                    return Lower;
                }
                if self.busy(now)
                    && self.successes >= 64
                    && self.failures.count_ones() <= 1
                    && self.cuts.count_ones() >= 4
                    && signal.is_some_and(|dbm| dbm >= -64)
                {
                    return Higher;
                }
                return Normal;
            }
            Lower => !allow_lower || self.backlog >= 8 || self.cuts != 0,
            Higher => signal.is_none_or(|dbm| dbm <= -70) || (self.cuts == 0 && !self.busy(now)),
        };
        if !live
            || stop
            || self.failures.count_ones() >= 3
            || (self.failures as u32).count_ones() >= 2
        {
            if current == Higher {
                self.cuts = 0;
            }
            self.retry_after = Some(now + Duration::from_secs(8));
            return Normal;
        }
        current
    }

    // The timer can beat a real wake by a fraction of a period. At
    // 18 Mb/s avoid another immediate send until that packet completes.
    // Never hold a wake on stale feedback, or after another real wake.
    pub(super) fn assisted_in_flight(&self, now: Instant, previous: Instant) -> bool {
        self.preset
            && self.successes >= CLEAN_RUN
            && self.recent(now, 2)
            && self.outstanding.iter().flatten().any(|&(_, _, at)| {
                at > previous && now.saturating_duration_since(at) < Duration::from_micros(1500)
            })
    }

    pub(super) fn full(&mut self, now: Instant, joining: bool) -> bool {
        self.expire(now);
        // Under load a third submission while two are waiting can push
        // all their reports beyond the matching window. Give an established
        // feedback stream one more period to drain before falling back.
        let grace = if self.successes >= CLEAN_RUN && self.busy(now) {
            3
        } else {
            2
        };
        self.assisting
            && self.recent(now, grace)
            && self.successes != 0
            && (self.outstanding.iter().flatten().count() >= 2
                || joining
                    && self
                        .outstanding
                        .iter()
                        .flatten()
                        .any(|&(_, _, at)| now.saturating_duration_since(at) < JOIN_GUARD))
    }

    pub(super) fn follow(&mut self, now: Instant) -> bool {
        if !self.can_follow || !self.recent(now, 2) {
            return false;
        }
        // Only real wakes can use the second driver slot. Refilling it
        // on every status crowds out the headset's microphone packets.
        self.expire(now);
        (self.assisting || self.successes >= CLEAN_RUN)
            && self.outstanding.iter().all(Option::is_none)
    }

    pub(super) fn refused(&mut self) {
        self.can_follow = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lower_rate_needs_an_isolated_failure_and_exits_when_airtime_runs_short() {
        use PlaybackRate::{Lower, Normal};
        let start = Instant::now();
        let report = |s: &mut StereoPacing, n: u32, preset, ok, waiting| {
            let at = start + INTERVAL * n;
            s.submitted(1, preset, n as u16, 1584, at);
            let done = at + INTERVAL / 2;
            assert!(s.status(n as u16, 1584, ok, done, waiting));
            done
        };
        for preset in [false, true] {
            let mut s = StereoPacing::default();
            for n in 0..96 {
                let at = report(&mut s, n, preset, n != 64, 0);
                assert_eq!(s.rate(at, Normal, true, None), Normal);
            }
            let ready = report(&mut s, 96, preset, true, 0);
            assert_eq!(s.rate(ready, Normal, false, None), Normal);
            assert_eq!(
                s.rate(ready, Normal, true, None),
                if preset { Lower } else { Normal }
            );
        }
        let ready = || {
            let mut s = StereoPacing::default();
            for n in 0..34 {
                report(&mut s, n, true, n != 1, 0);
            }
            let now = report(&mut s, 34, true, true, 0);
            assert_eq!(s.rate(now, Normal, true, None), Lower);
            (s, now)
        };
        let (mut s, now) = ready();
        assert_eq!(s.rate(now, Lower, false, None), Normal);
        assert_eq!(s.rate(now, Normal, true, None), Normal); // cooldown
        let (mut s, now) = ready();
        assert_eq!(s.rate(now + INTERVAL * 5, Lower, true, None), Normal);
        let (mut s, _) = ready();
        for n in 35..43 {
            let at = report(&mut s, n, true, true, 4);
            assert_eq!(
                s.rate(at, Lower, true, None),
                if n == 42 { Normal } else { Lower }
            );
        }
        let (mut s, _) = ready();
        s.skipped();
        let at = report(&mut s, 35, true, true, 0);
        assert_eq!(s.rate(at, Lower, true, None), Normal);
        let (mut s, _) = ready();
        report(&mut s, 35, true, false, 0);
        let at = report(&mut s, 36, true, false, 0);
        assert_eq!(s.rate(at, Lower, true, None), Normal);
    }

    #[test]
    fn higher_rate_requires_actual_skips_and_backs_off_on_failures() {
        let mut current = PlaybackRate::Normal;
        let mut higher = |s: &mut StereoPacing, at, signal| {
            current = s.rate(at, current, true, signal);
            current == PlaybackRate::Higher
        };
        let start = Instant::now();
        let mut s = StereoPacing::default();
        let report = |s: &mut StereoPacing, n: u32, ok: bool| {
            let at = start + INTERVAL * n;
            s.submitted(1, true, n as u16, 1584, at);
            let done = at + INTERVAL / 2;
            assert!(s.status(n as u16, 1584, ok, done, 8));
            done
        };
        // A deep queue alone doesn't justify risking more radio loss.
        for n in 0..80 {
            let at = report(&mut s, n, true);
            assert!(!higher(&mut s, at, Some(-55)));
        }
        for n in 80..84 {
            s.skipped();
            let at = report(&mut s, n, true);
            assert!(!higher(&mut s, at, None));
            assert!(!higher(&mut s, at, Some(-68)));
            assert_eq!(higher(&mut s, at, Some(-62)), n == 83);
        }
        let at = report(&mut s, 84, false);
        assert!(higher(&mut s, at, Some(-66)));
        let at = report(&mut s, 85, false);
        assert!(!higher(&mut s, at, Some(-66)));
        for n in 86..=1085 {
            if n % 20 == 0 {
                s.skipped();
            }
            let at = report(&mut s, n, true);
            assert_eq!(higher(&mut s, at, Some(-60)), n == 1085);
        }
        let at = report(&mut s, 1086, true);
        assert!(!higher(&mut s, at, Some(-70)));
    }

    #[test]
    fn feedback_expires_and_is_local_to_one_endpoint() {
        let mut s = StereoPacing::default();
        let base = Instant::now();
        for i in 0..8 {
            let at = base + INTERVAL * i;
            s.submitted(1, false, i as u16, 1584, at);
            assert!(s.status(i as u16, 1584, true, at + INTERVAL, 2));
        }
        let at = base + INTERVAL * 8;
        assert!(s.busy(at));
        assert_eq!(s.depth(1, at), RESERVE);
        assert_eq!(s.depth(2, at), NORMAL);
        assert!(s.follow(at));
        assert!(!s.follow(at + INTERVAL * 2));
        assert_eq!(s.depth(1, at + INTERVAL * RESERVE), NORMAL);

        s.submitted(1, false, 8, 1584, at);
        s.submitted(2, false, 9, 1584, at + INTERVAL);
        assert!(!s.status(8, 1584, true, at + INTERVAL, 4));
        assert!(!s.status(9, 1584, true, at + INTERVAL * 6, 4));
        assert_eq!(s.depth(2, at + INTERVAL * 6), NORMAL);
    }

    #[test]
    fn unreliable_generic_feedback_must_qualify_again() {
        let mut s = StereoPacing::default();
        let base = Instant::now();
        for i in 0..12 {
            let at = base + INTERVAL * i;
            s.submitted(1, false, i as u16, 1584, at);
            let ok = !matches!(i, 4 | 6);
            assert!(s.status(i as u16, 1584, ok, at + INTERVAL, 3));
            assert_eq!(s.active(at + INTERVAL), matches!(i,3..=5|10..=11));
            if !ok {
                assert!(!s.follow(at + INTERVAL));
            }
        }
    }

    #[test]
    fn late_feedback_does_not_refill_the_second_slot_or_stall_real_wakes() {
        let mut s = StereoPacing::default();
        let base = Instant::now();
        for i in 0..8 {
            let at = base + INTERVAL * i;
            s.submitted(1, true, i as u16, 1584, at);
            assert!(s.status(i as u16, 1584, true, at + INTERVAL, 3));
        }
        let at = base + INTERVAL * 8;
        s.submitted(1, true, 8, 1584, at);
        assert!(s.full(at, true));
        assert!(!s.full(at, false));
        s.submitted(1, true, 9, 1584, at + INTERVAL);
        assert!(s.full(at + INTERVAL * 2, false));
        assert!(!s.full(at + INTERVAL * 3, false));
        // A real wake transmitted after the feedback gap. The two older
        // confirmations should still count, but neither can clock a send.
        let late = at + INTERVAL * 3;
        s.submitted(1, true, 10, 1584, late);
        for seq in [8, 9] {
            assert!(s.status(seq, 1584, true, late, 4));
            assert!(!s.follow(late));
        }
        assert!(s.status(10, 1584, false, late + INTERVAL, 4));
        assert!(!s.follow(late + INTERVAL));
        assert!(s.active(late + INTERVAL));
        assert_eq!(s.depth(1, late + INTERVAL * RESERVE), NORMAL);
    }
}
