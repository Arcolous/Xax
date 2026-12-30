// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Stereo TX feedback belongs to one controller and one audio endpoint.
//! The radio's basic rate and the host's queue policy are independent.
use super::{PlaybackQueue, PlaybackRate};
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
const REPORT_WINDOW: u32 = 5;
// Matching reports on the shared MT7922 resumed after 165 and 266 ms
// despite continued controller traffic. This bounds retry eligibility
// only. It never extends an individual report or render deadline.
const RATE_RECOVERY_GAP: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RateRetry {
    #[default]
    None,
    FeedbackGap,
    MissedAck,
    // One probationary return to 36. A new failure ends the trial.
    Trying36,
}

#[derive(Default)]
pub(super) struct StereoPacing {
    endpoint: u8,
    pub(super) preset: bool,
    pub(super) competing_input: bool,
    pub(super) comparison: Option<Box<super::airtime::Comparison>>,
    pub(super) rate_input: Option<Box<super::airtime::RateInput>>,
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
    // An early retry cannot grant another retry in the same cooldown.
    retry: RateRetry,
}

impl StereoPacing {
    pub(super) fn endpoint(&self) -> u8 {
        self.endpoint
    }

    pub(super) fn skipped(&self) {
        self.missed.set(true);
    }

    pub(super) fn recent(&self, now: Instant, periods: u32) -> bool {
        self.ack_within(now, INTERVAL * periods)
    }

    fn ack_within(&self, now: Instant, limit: Duration) -> bool {
        self.last_ack
            .is_some_and(|at| now.saturating_duration_since(at) < limit)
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
        if slot.is_some() {
            self.rate_input = None;
        }
        if let Some(trial) = &mut self.comparison {
            if slot.is_some() {
                trial.missing();
            }
            trial.submitted(seq);
        }
        *slot = Some((seq, len, now));
        self.can_follow = false;
    }

    fn expire(&mut self, now: Instant) {
        for tx in &mut self.outstanding {
            if tx.is_some_and(|(_, _, at)| {
                now.saturating_duration_since(at) >= INTERVAL * REPORT_WINDOW
            }) {
                // Unreported transmissions cannot qualify a clean run
                // for an early split-channel retry, or keep one going.
                self.rate_input = None;
                if let Some(trial) = &mut self.comparison {
                    trial.missing();
                }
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
        if let Some(trial) = &mut self.comparison {
            trial.completion(sequence, sent, now, acked);
        }
        self.can_follow = acked;
        self.failures = (self.failures << 1) | u128::from(!acked);
        if !acked {
            if self.retry != RateRetry::Trying36 {
                self.retry = RateRetry::None;
            }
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
            if self.retry == RateRetry::MissedAck
                || (self.retry == RateRetry::FeedbackGap
                    && !self.ack_within(now, RATE_RECOVERY_GAP))
            {
                self.retry = RateRetry::None;
            }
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

    fn strong_link(&self, signal: Option<i8>) -> bool {
        self.successes >= 128 && signal.is_some_and(|dbm| dbm >= -56)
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
        queue: PlaybackQueue,
    ) -> PlaybackRate {
        use PlaybackRate::{Higher, Highest, Lower, Normal};
        let balanced = queue == PlaybackQueue::Balanced;
        // A monitored two-channel session uses the ordinary queue. Only
        // measured contention can qualify it for one early retry. Do not
        // enable the single-channel queue limit or the 54 Mb/s preset.
        let split = self
            .rate_input
            .as_ref()
            .is_some_and(|input| input.competing(now, self.retry == RateRetry::Trying36));
        let can_retry = queue != PlaybackQueue::Standard || split;
        // On a busy shared radio a single 40 ms gap can repeatedly cancel
        // a well-acknowledged run. With the balanced queue, keep
        // that rate on a strong link until assistance expires (96 ms).
        // Never extend the matching window for an individual report.
        let hold = balanced
            && matches!(current, Higher | Highest)
            && self.successes >= CLEAN_RUN
            && signal.is_some_and(|dbm| dbm >= -64);
        let live = self.preset && self.active(now) && (hold || self.recent(now, REPORT_WINDOW));
        let cooling = self.retry_after.is_some_and(|until| now < until);
        if !cooling {
            self.retry = RateRetry::None;
        }
        let stop = match current {
            Normal => {
                // Requalify at 24 Mb/s first. A negative report at a
                // faster rate resets the success run, as does a stall.
                if self.retry == RateRetry::Trying36
                    || !can_retry
                    || signal.is_none_or(|dbm| dbm < -60)
                    || (self.retry == RateRetry::FeedbackGap && !balanced)
                    || (self.retry == RateRetry::MissedAck && !live)
                {
                    self.retry = RateRetry::None;
                }
                let recovered = self.retry != RateRetry::None
                    && self.strong_link(signal)
                    && (self.cuts as u32).count_ones() >= 2;
                if !live || (cooling && !recovered) {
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
                // On the measured two-pad link the faster rate helped
                // input, but also lost more ACKs. Require actual audio
                // skips even on a strong link with 128 straight successes.
                let cuts = self.cuts.count_ones();
                if self.busy(now)
                    && self.successes >= 64
                    && self.failures.count_ones() <= 1
                    && (cuts >= 4
                        || (self.competing_input && cuts >= 2 && self.strong_link(signal))
                        || (split && recovered))
                    && signal.is_some_and(|dbm| dbm >= -64)
                {
                    self.retry = if self.retry == RateRetry::MissedAck {
                        // Measure new cuts separately from the pressure
                        // at 24 Mb/s which qualified the split retry.
                        if split {
                            self.cuts = 0;
                        }
                        RateRetry::Trying36
                    } else {
                        RateRetry::None
                    };
                    return Higher;
                }
                return Normal;
            }
            Lower => !allow_lower || self.backlog >= 8 || self.cuts != 0,
            Higher if self.retry == RateRetry::Trying36 => {
                // Leave 54 Mb/s off for the entire cooldown. This trial
                // ends even on a single new negative report at 36.
                !can_retry
                    || self.failures != 0
                    || (split && self.cuts.count_ones() >= 2)
                    || !self.recent(now, REPORT_WINDOW)
                    || signal.is_none_or(|dbm| dbm < -60)
                    || (self.cuts == 0 && !self.busy(now))
            }
            Higher => {
                // The highest rate lost ACKs with the stock queue. Only
                // try it after a full clean window on a strong link
                // with the measured queue in effect and ongoing skips.
                if balanced
                    && live
                    && self.recent(now, REPORT_WINDOW)
                    && self.strong_link(signal)
                    && self.busy(now)
                    && (self.cuts as u32).count_ones() >= 2
                {
                    return Highest;
                }
                signal.is_none_or(|dbm| dbm <= -70) || (self.cuts == 0 && !self.busy(now))
            }
            Highest => {
                !balanced
                    || self.failures != 0
                    || signal.is_none_or(|dbm| dbm < -60)
                    || (self.cuts == 0 && !self.busy(now))
            }
        };
        if !live
            || stop
            || self.failures.count_ones() >= 3
            || (self.failures as u32).count_ones() >= 2
        {
            self.retry = if cooling {
                RateRetry::None
            } else if current == Highest
                && balanced
                && self.strong_link(signal)
                && !self.recent(now, RESERVE)
                && self.ack_within(now, RATE_RECOVERY_GAP)
            {
                RateRetry::FeedbackGap
            } else if (current == Higher && can_retry || current == Highest && balanced)
                && live
                && self.failures != 0
                && self.busy(now)
                && signal.is_some_and(|dbm| dbm >= -56)
            {
                RateRetry::MissedAck
            } else {
                RateRetry::None
            };
            if matches!(current, Higher | Highest) {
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

    // Letting every wake submit during a stall on the MT7922 can put
    // over a second of old audio in the driver. Give up on pacing if
    // reports disappear altogether. Never extend a report's lifetime.
    fn solo_backlog(&self, now: Instant, pending: usize) -> bool {
        let Some(ack) = self.last_ack else {
            return false;
        };
        let gap = now.saturating_duration_since(ack);
        if !self.preset || pending < 2 || gap >= Duration::from_secs(2) {
            return false;
        }
        // Allow a third send during a brief gap. After a whole report
        // window without an ACK, allow two in 28 ms to help the driver
        // drain. A completion immediately frees its slot.
        pending >= 3
            || gap >= INTERVAL * REPORT_WINDOW
                && self.outstanding.iter().flatten().all(|&(_, _, at)| {
                    now.saturating_duration_since(at) < Duration::from_millis(28)
                })
    }

    pub(super) fn full(&mut self, now: Instant, joining: bool, solo: bool) -> bool {
        self.expire(now);
        if !self.assisting {
            return false;
        }
        let pending = self.outstanding.iter().flatten().count();
        if solo && self.solo_backlog(now, pending) {
            return true;
        }
        // On the shared MT7922, two stereo sends in the card at once
        // delayed the other pad's reports. A matching completion can
        // release the next period immediately. If feedback slows or fails,
        // real wakes regain the second slot without waiting for expiry.
        if self.competing_input
            && self.preset
            && !solo
            && !joining
            && pending != 0
            && self.successes >= CLEAN_RUN
            && self.recent(now, 2)
        {
            return true;
        }
        // Under load a third submission while two are waiting can push
        // all their reports beyond the matching window. Give an established
        // feedback stream one more period to drain before falling back.
        let grace = if self.successes >= CLEAN_RUN && self.busy(now) {
            3
        } else {
            2
        };
        self.recent(now, grace)
            && self.successes != 0
            && (pending >= 2
                || joining
                    && self
                        .outstanding
                        .iter()
                        .flatten()
                        .any(|&(_, _, at)| now.saturating_duration_since(at) < JOIN_GUARD))
    }

    // Called after full() has expired old reports, only for one fresh
    // period on a real wake. A successful status can service it directly.
    pub(super) fn yield_to_input(&mut self, now: Instant, expires: Instant) -> bool {
        if self.comparison.is_none()
            || self.preset
            || self.successes < CLEAN_RUN
            || !self.recent(now, 2)
            || !self.outstanding.iter().flatten().any(|&(_, _, sent)| {
                // The existing completion path must be able to send
                // immediately. Don't wait for a timer or a stale report.
                (self.single_gap()..INTERVAL * 3 / 2).contains(&now.saturating_duration_since(sent))
            })
        {
            return false;
        }
        self.comparison
            .as_mut()
            .is_some_and(|c| c.opportunity(now, expires))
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
    use PlaybackQueue::{Balanced, Shared, Standard};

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
                assert_eq!(s.rate(at, Normal, true, None, Standard), Normal);
            }
            let ready = report(&mut s, 96, preset, true, 0);
            assert_eq!(s.rate(ready, Normal, false, None, Standard), Normal);
            assert_eq!(
                s.rate(ready, Normal, true, None, Standard),
                if preset { Lower } else { Normal }
            );
        }
        let ready = || {
            let mut s = StereoPacing::default();
            for n in 0..34 {
                report(&mut s, n, true, n != 1, 0);
            }
            let now = report(&mut s, 34, true, true, 0);
            assert_eq!(s.rate(now, Normal, true, None, Standard), Lower);
            (s, now)
        };
        let (mut s, now) = ready();
        assert_eq!(s.rate(now, Lower, false, None, Standard), Normal);
        assert_eq!(s.rate(now, Normal, true, None, Standard), Normal); // cooldown
        let (mut s, now) = ready();
        assert_eq!(
            s.rate(now + INTERVAL * 5, Lower, true, None, Standard),
            Normal
        );
        let (mut s, _) = ready();
        for n in 35..43 {
            let at = report(&mut s, n, true, true, 4);
            assert_eq!(
                s.rate(at, Lower, true, None, Standard),
                if n == 42 { Normal } else { Lower }
            );
        }
        let (mut s, _) = ready();
        s.skipped();
        let at = report(&mut s, 35, true, true, 0);
        assert_eq!(s.rate(at, Lower, true, None, Standard), Normal);
        let (mut s, _) = ready();
        report(&mut s, 35, true, false, 0);
        let at = report(&mut s, 36, true, false, 0);
        assert_eq!(s.rate(at, Lower, true, None, Standard), Normal);
    }

    #[test]
    fn competing_input_releases_the_second_slot_on_stale_or_failed_feedback() {
        let now = Instant::now();
        let mut s = clean_history(now);
        s.submitted(1, true, 128, 1584, now);
        assert!(!s.full(now, false, false));
        s.competing_input = true;
        assert!(!s.full(now, false, true));
        assert!(s.full(now + INTERVAL, false, false));
        assert!(!s.full(now + INTERVAL * 2, false, false));
        let next = now + INTERVAL * 2;
        assert!(s.status(128, 1584, false, next, 1));
        for n in 0..=4 {
            let t = next + INTERVAL * n;
            s.submitted(1, true, 129 + n as u16, 1584, t);
            assert_eq!(s.full(t, false, false), n == 4);
            assert!(s.status(129 + n as u16, 1584, true, t, 1));
        }
    }

    #[test]
    fn competing_input_needs_skips_and_a_clean_strong_link_to_raise_the_rate_early() {
        use PlaybackRate::{Higher, Normal};
        let mut s = StereoPacing::default();
        let start = Instant::now();
        for n in 0..128 {
            let t = start + INTERVAL * n;
            if n == 100 || n == 126 {
                s.skipped();
            }
            s.submitted(1, true, n as u16, 1584, t);
            s.competing_input = true;
            assert!(s.status(n as u16, 1584, true, t, 2));
            assert_eq!(s.rate(t, Normal, false, Some(-57), Standard), Normal);
            assert_eq!(s.rate(t, Normal, false, None, Standard), Normal);
            assert_eq!(
                s.rate(t, Normal, false, Some(-56), Standard),
                if n == 127 { Higher } else { Normal }
            );
        }
        let t = start + INTERVAL * 127;
        s.competing_input = false;
        assert_eq!(s.rate(t, Normal, false, Some(-50), Standard), Normal);
        s.competing_input = true;
        for n in 128..130 {
            let t = start + INTERVAL * n;
            s.submitted(1, true, n as u16, 1584, t);
            assert!(s.status(n as u16, 1584, false, t, 2));
            assert_eq!(
                s.rate(t, Higher, false, Some(-50), Standard),
                if n == 128 { Higher } else { Normal }
            );
        }
    }

    #[test]
    fn higher_rate_requires_actual_skips_and_backs_off_on_failures() {
        let mut current = PlaybackRate::Normal;
        let mut higher = |s: &mut StereoPacing, at, signal| {
            current = s.rate(at, current, true, signal, Standard);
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
    fn balanced_queue_can_hold_but_never_start_a_rate_during_a_brief_gap() {
        use PlaybackRate::{Higher, Normal};
        let start = Instant::now();
        for (queue, signal, current, gap, expected) in [
            (Balanced, Some(-64), Higher, 5, Higher),
            (Balanced, Some(-64), Higher, 11, Higher),
            (Balanced, Some(-64), Higher, 12, Normal),
            (Standard, Some(-64), Higher, 5, Normal),
            (Balanced, Some(-65), Higher, 5, Normal),
            (Balanced, None, Higher, 5, Normal),
            (Balanced, Some(-54), Normal, 5, Normal),
        ] {
            let mut s = StereoPacing::default();
            for n in 0..70 {
                let at = start + INTERVAL * n;
                s.skipped();
                s.submitted(1, true, n as u16, 1584, at);
                assert!(s.status(n as u16, 1584, true, at, 6));
            }
            let sent = start + INTERVAL * 69;
            s.submitted(1, true, 70, 1584, sent);
            let now = sent + INTERVAL * gap;
            assert!(!s.status(70, 1584, true, now, 6));
            assert_eq!(s.rate(now, current, true, signal, queue), expected);
        }
    }

    #[test]
    fn highest_rate_needs_a_balanced_queue_and_backs_off_on_one_failure() {
        use PlaybackRate::{Higher, Highest, Normal};
        let mut s = StereoPacing::default();
        let start = Instant::now();
        let mut rate = Normal;
        for n in 0..128 {
            let now = start + INTERVAL * n;
            s.skipped();
            s.submitted(1, true, n as u16, 1584, now);
            assert!(s.status(n as u16, 1584, true, now, 5));
            if n < 127 {
                rate = s.rate(now, rate, true, Some(-52), Balanced);
                assert_eq!(rate, if n < 63 { Normal } else { Higher });
            }
        }
        let now = start + INTERVAL * 128;
        assert_eq!(s.rate(now, Higher, true, Some(-52), Standard), Higher);
        assert_eq!(s.rate(now, Higher, true, Some(-57), Balanced), Higher);
        assert_eq!(s.rate(now, Higher, true, Some(-56), Balanced), Highest);
        assert_eq!(s.rate(now, Highest, true, Some(-58), Balanced), Highest);
        s.submitted(1, true, 128, 1584, now);
        assert!(s.status(128, 1584, false, now, 5));
        assert_eq!(s.rate(now, Highest, true, Some(-52), Balanced), Normal);
        assert_eq!(s.rate(now, Normal, true, Some(-52), Balanced), Normal);
    }

    #[test]
    fn only_short_balanced_feedback_gaps_can_retry_after_128_fresh_successes() {
        use PlaybackRate::{Higher, Highest, Normal};
        let start = Instant::now();
        // The driver crossed the 96 ms threshold before the first
        // fresh acknowledgment, while the controller was still present.
        for (previous, resume_ms, signal, queue, retry) in [
            (Highest, 165, Some(-54), Balanced, true),
            (Highest, 266, Some(-56), Balanced, true),
            (Highest, 165, Some(-57), Balanced, false),
            (Highest, 165, None, Balanced, false),
            (Highest, 165, Some(-54), Standard, false),
            (Highest, 300, Some(-54), Balanced, false),
            (Higher, 165, Some(-54), Balanced, false),
            (PlaybackRate::Lower, 165, Some(-54), Balanced, false),
        ] {
            let mut s = clean_history(start);
            let gap = start + Duration::from_millis(100);
            let resume = start + Duration::from_millis(resume_ms);
            assert_eq!(s.rate(gap, previous, true, signal, queue), Normal);
            for n in 0..128 {
                let at = resume + INTERVAL * n - INTERVAL / 2;
                s.skipped();
                s.submitted(1, true, n as u16, 1584, at);
                let done = at + INTERVAL / 2;
                assert!(s.status(n as u16, 1584, true, done, 5));
                assert_eq!(
                    s.rate(done, Normal, true, Some(-54), Balanced),
                    if n == 127 && retry { Higher } else { Normal }
                );
            }
        }
    }

    fn clean_history(now: Instant) -> StereoPacing {
        let mut s = StereoPacing::default();
        record_successes(&mut s, now);
        s
    }

    fn record_successes(s: &mut StereoPacing, now: Instant) {
        for n in 0..128 {
            let at = now - INTERVAL * (127 - n);
            s.skipped();
            s.submitted(1, true, n as u16, 1584, at);
            assert!(s.status(n as u16, 1584, true, at, 5));
        }
    }

    fn fall_back_on_loss(
        now: Instant,
        rate: PlaybackRate,
        queue: PlaybackQueue,
        signal: Option<i8>,
    ) -> StereoPacing {
        use PlaybackRate::{Higher, Normal};
        let mut s = clean_history(now - INTERVAL * 2);
        // At 36 a second failure is necessary. At 54 one is enough.
        if rate == Higher {
            let t = now - INTERVAL;
            s.submitted(1, true, 128, 1584, t);
            assert!(s.status(128, 1584, false, t, 8));
            assert_eq!(s.rate(t, rate, true, signal, queue), Higher);
        }
        s.submitted(1, true, 129, 1584, now);
        assert!(s.status(129, 1584, false, now, 8));
        assert_eq!(s.rate(now, rate, true, signal, queue), Normal);
        s
    }

    #[test]
    fn shared_loss_allows_one_36_retry_only_after_fresh_successes_and_skips() {
        use PlaybackRate::{Higher, Highest, Normal};
        let start = Instant::now();
        for (previous, queue, signal, retry) in [
            (Higher, Shared, -56, true),
            (Higher, Balanced, -54, true),
            (Highest, Balanced, -56, true),
            (Higher, Standard, -50, false),
            (Higher, Shared, -57, false),
            (Highest, Balanced, -57, false),
        ] {
            let mut s = fall_back_on_loss(start, previous, queue, Some(signal));
            for n in 1..=128 {
                let t = start + INTERVAL * n;
                s.skipped();
                s.submitted(1, true, n as u16, 1584, t);
                assert!(s.status(n as u16, 1584, true, t, 8));
                assert_eq!(
                    s.rate(t, Normal, true, Some(-54), queue),
                    if retry && n == 128 { Higher } else { Normal }
                );
            }
            if retry {
                // A balanced queue still cannot go straight to 54.
                for n in 129..=1000 {
                    let t = start + INTERVAL * n;
                    s.skipped();
                    s.submitted(1, true, n as u16, 1584, t);
                    assert!(s.status(n as u16, 1584, true, t, 8));
                    assert_eq!(
                        s.rate(t, Higher, true, Some(-54), Balanced),
                        if n == 1000 { Highest } else { Higher }
                    );
                }
            }
        }
    }

    #[test]
    fn missed_ack_retry_needs_continuous_shared_feedback_and_pressure() {
        use PlaybackRate::{Higher, Normal};
        let start = Instant::now();
        for fault in ["nack", "weak", "other", "no skips", "old skips", "stall"] {
            let mut s = fall_back_on_loss(start, Higher, Shared, Some(-54));
            for n in 1..=180 {
                let t = start + INTERVAL * n;
                if fault == "stall" && n <= 5 {
                    assert_eq!(s.rate(t, Normal, true, Some(-54), Shared), Normal);
                    continue;
                }
                if fault != "no skips" && (fault != "old skips" || n <= 20) {
                    s.skipped();
                }
                s.submitted(1, true, n as u16, 1584, t);
                assert!(s.status(n as u16, 1584, fault != "nack" || n != 7, t, 8));
                let queue = if fault == "other" && n == 7 {
                    Standard
                } else {
                    Shared
                };
                let dbm = if fault == "weak" && n == 7 { -61 } else { -54 };
                assert_eq!(s.rate(t, Normal, true, Some(dbm), queue), Normal, "{fault}");
            }
        }
    }

    #[test]
    fn probation_stops_on_first_fault_and_cannot_retry_again() {
        use PlaybackRate::{Higher, Highest, Normal};
        let start = Instant::now();
        for fault in ["nack", "weak", "other", "stall"] {
            let mut s = fall_back_on_loss(start, Highest, Balanced, Some(-54));
            let t = start + INTERVAL * 128;
            record_successes(&mut s, t);
            assert_eq!(s.rate(t, Normal, true, Some(-54), Balanced), Higher);
            let now = t + INTERVAL * if fault == "stall" { 5 } else { 1 };
            if fault == "nack" {
                s.submitted(1, true, 130, 1584, now);
                assert!(s.status(130, 1584, false, now, 8));
            }
            let queue = if fault == "other" { Standard } else { Balanced };
            let signal = if fault == "weak" { None } else { Some(-54) };
            assert_eq!(s.rate(now, Higher, true, signal, queue), Normal, "{fault}");
            let last = now + INTERVAL * 128;
            record_successes(&mut s, last);
            assert_eq!(s.rate(last, Normal, true, Some(-54), Balanced), Normal);
        }
    }

    #[test]
    fn a_second_stall_in_the_same_cooldown_requires_the_full_wait() {
        use PlaybackRate::{Higher, Highest, Normal};
        let start = Instant::now();
        let mut s = clean_history(start);
        let mut last = start;
        for expected in [Higher, Normal] {
            let gap = last + Duration::from_millis(100);
            assert_eq!(s.rate(gap, Highest, true, Some(-54), Balanced), Normal);
            last += INTERVAL * 150;
            record_successes(&mut s, last);
            assert_eq!(s.rate(last, Normal, true, Some(-54), Balanced), expected);
            if expected == Higher {
                assert_eq!(s.rate(last, Higher, true, Some(-54), Balanced), Highest);
            }
        }
    }

    #[test]
    fn a_rate_retry_still_requires_continuous_feedback_and_recent_skips() {
        use PlaybackRate::{Highest, Normal};
        let start = Instant::now();
        for fault in ["nack", "weak", "second pad", "no skips", "stale skips"] {
            let mut s = clean_history(start);
            let gap = start + Duration::from_millis(100);
            assert_eq!(s.rate(gap, Highest, true, Some(-54), Balanced), Normal);
            for n in 0..160 {
                let at = gap + INTERVAL * n;
                if fault != "no skips" && (fault != "stale skips" || n < 32) {
                    s.skipped();
                }
                s.submitted(1, true, n as u16, 1584, at);
                let done = at + INTERVAL / 2;
                let ok = fault != "nack" || n != 4;
                assert!(s.status(n as u16, 1584, ok, done, 5));
                let signal = if fault == "weak" && n == 3 { -65 } else { -54 };
                let queue = if fault == "second pad" && n == 3 {
                    Standard
                } else {
                    Balanced
                };
                assert_eq!(
                    s.rate(done, Normal, true, Some(signal), queue),
                    Normal,
                    "{fault}"
                );
            }
        }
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
    fn prolonged_solo_stall_spaces_pairs_until_feedback_recovers() {
        let mut s = StereoPacing::default();
        let start = Instant::now();
        s.submitted(1, true, 1, 1584, start);
        let ack = start + INTERVAL;
        assert!(s.status(1, 1584, true, ack, 1));

        let at = ack + INTERVAL * 3;
        s.submitted(1, true, 2, 1584, at);
        s.submitted(1, true, 3, 1584, at + INTERVAL);
        let ms = |n| at + Duration::from_millis(n);
        assert!(!s.full(ms(15), false, true)); // 39 ms since the ACK
        assert!(s.full(ms(16), false, true));
        assert!(!s.full(ms(16), false, false));
        assert!(s.full(ms(27), false, true));
        assert!(!s.full(ms(28), false, true));
        // The older send can still complete before its 40 ms deadline.
        assert!(s.status(2, 1584, true, ms(29), 1));
        assert!(!s.full(ms(29), false, true));
        assert!(!s.follow(ms(29)));
        assert!(s.status(3, 1584, true, ms(30), 1));
        assert!(s.follow(ms(30)));
    }

    #[test]
    fn stalled_preset_releases_on_completion_expiry_or_lost_feedback() {
        let start = Instant::now();
        let stalled = |preset, gap| {
            let mut s = StereoPacing::default();
            for i in 0..8 {
                let at = start + INTERVAL * i;
                s.submitted(1, preset, i as u16, 1584, at);
                assert!(s.status(i as u16, 1584, true, at + INTERVAL, 2));
            }
            let at = start + INTERVAL * 8 + gap;
            for i in 0..3 {
                s.submitted(1, preset, 8 + i as u16, 1584, at + INTERVAL * i);
            }
            (s, at)
        };
        // Generic feedback qualified for assistance before it stalled.
        // Real wakes must still be free to submit after the usual grace.
        let (mut generic, at) = stalled(false, Duration::ZERO);
        assert!(generic.active(at + INTERVAL * 3));
        assert!(!generic.full(at + INTERVAL * 3, false, true));

        let (mut s, at) = stalled(true, Duration::ZERO);
        let now = at + INTERVAL * 3;
        assert!(s.full(now, false, true));
        assert!(!s.full(now, false, false));
        assert!(!s.status(8, 1583, true, now, 1));
        assert!(s.full(now, false, true));
        assert!(s.status(8, 1584, false, now, 1));
        assert!(!s.full(now, false, true));
        assert!(!s.follow(now));

        let (mut s, at) = stalled(true, Duration::from_millis(500));
        assert!(!s.active(at));
        assert_eq!(s.depth(1, at), NORMAL);
        assert!(s.full(at + INTERVAL * 4, false, true));
        assert!(!s.full(at + INTERVAL * 5, false, true));
        assert!(!s.status(8, 1584, true, at + INTERVAL * 5, 2));
        assert!(!s.follow(at + INTERVAL * 5));

        let (mut s, at) = stalled(true, Duration::from_secs(2) - INTERVAL * 4);
        assert!(s.full(at + INTERVAL * 3, false, true));
        assert!(!s.full(at + INTERVAL * 4, false, true));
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
        assert!(s.full(at, true, false));
        assert!(!s.full(at, false, true));
        s.submitted(1, true, 9, 1584, at + INTERVAL);
        assert!(s.full(at + INTERVAL * 2, false, true));
        assert!(!s.full(at + INTERVAL * 3, false, true));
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
