// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Per-association feedback for host-managed gamepads. Polls and optional
//! TX status estimate timing. Only fresh delivered reports can establish
//! an input mismatch or confirm a correction.
mod clock;
use crate::status::{ReplyTiming, Timings};
use clock::Clock;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Fixed,
    Automatic,
    // Comparison without controller-specific defaults or guided calibration.
    Cold,
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}
const COOLDOWN: Duration = Duration::from_secs(10);

fn us(value: u32) -> Duration {
    Duration::from_micros(value.into())
}

// Freeze a trial's starting point. Vary only the phase, and stay inside
// one observed report cycle even if completion feedback is unavailable.
#[derive(Clone, Copy)]
struct Phase {
    cycle: u32,
    lead: u32,
    attempt: u8,
}

impl Phase {
    fn lead(self) -> u32 {
        match self.attempt {
            1 => self.lead - self.lead / 4,
            2 => self.lead + (self.cycle - self.lead) / 4,
            _ => self.lead,
        }
        .clamp(self.cycle / 16, self.cycle * 15 / 16)
    }

    fn next(self) -> Option<Self> {
        (self.attempt < 2).then(|| Self {
            attempt: self.attempt + 1,
            ..self
        })
    }

    fn delay(self, interval: u32) -> Duration {
        us(interval.saturating_sub(self.lead()))
    }
}

#[derive(Default)]
enum Pacing {
    #[default]
    Normal,
    Testing {
        phase: Phase,
        reason: &'static str,
        until: Instant,
        quick: u16,
        start: Instant,
        sent: bool,
    },
    Confirmed(Phase),
    Cooling(Instant),
}

#[derive(Clone, Copy)]
struct Slow {
    start: Instant,
    us: u32,
    corroborated: bool,
}

struct Prediction {
    start: Instant,
    period: u32,
    phase: Phase,
    sent: u8,
    rechecking: bool,
    last_sent: Option<(Instant, ReplyTiming)>,
}

impl Prediction {
    fn delay(&self) -> Duration {
        self.phase.delay(self.period)
    }

    fn follow(&mut self, gap: Duration, advance: u8) {
        // Backlogged input can land on a shorter clock than idle polls.
        // A timer due at the new wake keeps getting cancelled, so waiting
        // for successful submissions to move it can lock out recovery.
        // Use sequence time only if it agrees within half a fast cycle.
        let cycle = self.phase.cycle;
        let ticks = cycle * u32::from(advance);
        let observed = gap.as_micros() as u32;
        let next = if ticks.abs_diff(observed) <= cycle / 2 {
            ticks.min(observed)
        } else {
            observed
        };
        let margin = self.phase.lead().min(cycle / 5);
        if self.delay() + us(margin) > us(next) {
            self.period = self.period.min(next);
        }
    }
}

#[derive(Default)]
pub(super) struct Recovery {
    last: Option<(Instant, u8)>,
    quick: u8,
    clock: Clock,
    setup_attempts: u32,
    queued: u8,
    retried_setup: bool,
    shifted: Option<Instant>,
    pause: Option<Instant>,
    rejoin: Option<(Instant, Instant)>,
    pacing: Pacing,
    slow: [Option<Slow>; 4],
    prediction: Option<Prediction>,
    idle_sent: Option<(Instant, ReplyTiming)>,
    restored: Option<ReplyTiming>,
    learned: Option<ReplyTiming>,
    retry_after: Option<Instant>,
}

impl ReplyTiming {
    pub(super) fn valid(self, idle: bool) -> bool {
        let cycle = self.report_us;
        (2_000..20_000).contains(&cycle)
            && if idle {
                (6 * cycle..=10 * cycle).contains(&self.interval_us)
                    && self.delay_us < self.interval_us
                    && self.interval_us - self.delay_us <= cycle
            } else {
                self.interval_us == cycle
                    && (cycle / 16..=cycle * 15 / 16).contains(&cycle.saturating_sub(self.delay_us))
            }
    }
}

impl Recovery {
    // Only confirmed measurements cross associations. Never restore a
    // deadline, outstanding frame, trial counter or synthetic wake.
    pub fn timings(&self) -> Timings {
        let active = match self.pacing {
            Pacing::Confirmed(p) => Some(ReplyTiming {
                report_us: p.cycle,
                interval_us: p.cycle,
                delay_us: p.cycle - p.lead(),
            }),
            _ => self.restored,
        };
        Timings {
            active,
            idle: self.learned,
        }
    }

    pub fn restore(&mut self, timings: Timings) {
        self.restored = timings.active.filter(|t| t.valid(false));
        self.learned = timings.idle.filter(|t| t.valid(true));
        // The first input may already have triggered a setup-retry
        // trial between housekeeping ticks. Prefer the proven phase.
        if self.restored.is_some() && matches!(self.pacing, Pacing::Testing { .. }) {
            self.pacing = Pacing::Normal;
            self.shifted = None;
        }
        self.check_cycle();
    }

    fn check_cycle(&mut self) {
        if let Some(t) = self.restored
            && matches!(self.pacing, Pacing::Normal)
            && self.clock.fast_gap(us(t.report_us))
        {
            self.pacing = Pacing::Confirmed(Phase {
                cycle: t.report_us,
                lead: t.report_us - t.delay_us,
                attempt: 0,
            });
            self.restored = None;
        }
        if let Some(t) = self.timings().active
            && self.clock.changed(t.report_us)
        {
            self.restored = None;
            self.pacing = Pacing::Normal;
            self.pause = None;
            self.shifted = None;
        }
        if let Some(t) = self.learned
            && (self.clock.changed(t.report_us)
                || self
                    .clock
                    .idle_period()
                    .is_some_and(|period| period.abs_diff(t.interval_us) > t.report_us / 2))
        {
            self.learned = None;
        }
    }

    pub fn wake(&mut self, gap: Duration) {
        self.clock.wake(gap);
    }

    pub fn sent(&mut self, sequence: u16, now: Instant) {
        self.clock.sent(sequence, now);
    }

    pub fn status(&mut self, sequence: u16, success: bool, now: Instant) {
        self.clock.status(sequence, success, now);
    }

    pub fn cycle(&self) -> Option<Duration> {
        self.clock.period().map(us)
    }

    pub fn late_replies(&self) -> bool {
        self.clock.late()
    }

    pub fn retried_setup(&mut self) {
        self.retried_setup = true;
    }

    fn phase(&self) -> Option<Phase> {
        let cycle = self.clock.period()?;
        let lead = self.clock.lead(cycle);
        Some(Phase {
            cycle,
            lead,
            attempt: 0,
        })
    }

    fn active_phase(&self) -> Option<Phase> {
        match self.pacing {
            Pacing::Testing { phase, .. } | Pacing::Confirmed(phase) => Some(phase),
            _ => None,
        }
    }

    pub fn next_poll(&mut self, gap: Duration) -> Option<Duration> {
        if !self.clock.fast_gap(gap) {
            return None;
        }
        let mut phase = self.phase()?;
        phase.attempt = ((self.setup_attempts / 3) % 3) as u8;
        self.setup_attempts = self.setup_attempts.saturating_add(1);
        Some(phase.delay(phase.cycle))
    }

    pub fn state(&self) -> (bool, Option<u8>, Option<Duration>, bool) {
        (
            self.every_wake(),
            if let Pacing::Testing { phase, .. } = self.pacing {
                Some(phase.attempt)
            } else {
                None
            },
            self.delay(),
            self.prediction.is_some(),
        )
    }

    pub fn announce(&self, id: u8) {
        let (active, trial, delay, testing) = self.state();
        let pace = if trial.is_some() {
            "trying predicted replies"
        } else if active {
            "confirmed predicted replies"
        } else {
            "default"
        };
        let wake = match delay {
            Some(d) => format!(
                "{} {} µs wake delay",
                if testing { "trying" } else { "retained" },
                d.as_micros()
            ),
            None => "default wake delay".into(),
        };
        let source = self.clock.completion().map_or_else(
            || "phase search".into(),
            |t| format!("TX completion {t} µs"),
        );
        let phase = self.active_phase().map_or_else(String::new, |p| {
            format!(" · active delay {} µs", p.delay(p.cycle).as_micros())
        });
        let reason = match self.pacing {
            Pacing::Testing { reason, .. } => reason,
            _ => "",
        };
        session_info!(
            "Slot {id} · Adaptive timing · pacing {pace} · {wake} · report cycle {} µs · {source}{phase}{reason}",
            self.clock.period().unwrap_or_default()
        );
    }

    pub fn every_wake(&self) -> bool {
        self.active_phase().is_some()
    }

    pub fn anticipate_idle(&self) -> bool {
        // During a verified slow polling run on a late card, position the
        // reply before the stick moves. No fast input history means no
        // preemptive traffic. Only fresh input can confirm a correction.
        matches!(self.pacing, Pacing::Normal)
            && self.retry_after.is_none()
            && self.clock.idle_period().is_some()
            && self.clock.late()
    }

    fn wake_phase(&self) -> Option<Phase> {
        // Start with the lead that worked during play. Changing the
        // interval doesn't change the card's transmission time.
        let mut phase = self.phase()?;
        if let Some(active) = self.active_phase() {
            phase.lead = active.lead();
        }
        Some(phase)
    }

    pub fn slow_wake(&self, gap: Duration, seeded: bool) -> bool {
        (seeded || self.every_wake() || self.delay().is_some() || self.anticipate_idle())
            && self.clock.slow_period(gap).is_some()
    }

    // Persist a phase relative to the wake it successfully reached.
    // A shift in the slow clock can consume most of the receive window
    // even if the fast clock and card latency have not changed.
    fn retained_lead(&self, period: u32) -> Option<u32> {
        let t = self.learned?;
        let cycle = self.clock.period()?;
        if !self.clock.fast_gap(us(t.report_us)) || t.interval_us.abs_diff(period) > cycle / 2 {
            return None;
        }
        let lead = if t.interval_us.abs_diff(period) <= cycle / 16 {
            period.checked_sub(t.delay_us)?
        } else {
            t.interval_us - t.delay_us
        };
        (cycle / 5..cycle).contains(&lead).then_some(lead)
    }

    pub fn slow_delay(&self, gap: Duration, seeded: bool) -> Option<Duration> {
        // A short pair of reports can interrupt a run of slow wakes.
        // Keep just one prediction from the newer wake until normal
        // reporting actually resumes. A fresh wake always supersedes it.
        if let Some(p) = &self.prediction
            && self.quick < 3
            && self.clock.fast_gap(gap)
        {
            return Some(p.delay());
        }
        if !seeded && !self.every_wake() && self.delay().is_none() && !self.anticipate_idle() {
            return None;
        }
        let interval = self.clock.slow_period(gap)?;
        if let Some(p) = &self.prediction {
            return Some(p.delay());
        }
        if let Some(lead) = self.retained_lead(interval) {
            return Some(us(interval - lead));
        }
        Some(self.wake_phase()?.delay(interval))
    }

    pub fn fast_return_fallback(&self, gap: Duration) -> Option<Duration> {
        // A primary report one cycle after a poll can start a trial in
        // report(). Reserve the same fallback now so that updating the
        // trial cannot overwrite its already scheduled fast response.
        if self.clock.fast_gap(gap) {
            self.slow_delay(us(self.clock.idle_period()?), false)
        } else {
            None
        }
    }

    // The first input can be followed by a fast report, then another
    // slow wake. The slow prediction alone leaves that first fast
    // report uncovered. Move the ordinary empty reply into the proven
    // active phase, keeping the slow deadline as a fallback. Called
    // before the current report has been added to the input history.
    pub fn return_window(&self, now: Instant) -> Option<(Instant, Instant)> {
        let Pacing::Confirmed(phase) = self.pacing else {
            return None;
        };
        let idle = self.clock.idle_period()?;
        let (previous, _) = self.last?;
        let returning = now.saturating_duration_since(previous) > us(idle * 2)
            || (self.prediction.is_some() && self.quick < 2);
        // A fast card should answer in the current window. A restored
        // profile alone says nothing about this session's TX latency.
        if !returning
            || self.retry_after.is_some()
            || !self.clock.fast_gap(us(phase.cycle))
            || !self.clock.late()
        {
            return None;
        }
        // The first fast window has no preceding run of reports to
        // absorb a late transmission. Aim one eighth of a cycle into
        // it. Advance by at most that much from the confirmed phase,
        // without changing the offset used for sustained play.
        let margin = phase.cycle / 8;
        let lead = self
            .clock
            .completion()?
            .saturating_sub(margin)
            .clamp(phase.lead(), phase.lead() + margin)
            .min(phase.cycle * 15 / 16);
        Some((now + us(phase.cycle - lead), now + us(phase.cycle)))
    }

    pub fn active_delay(&mut self, now: Instant, previous: Instant) -> Option<Duration> {
        let phase = self.active_phase()?;
        if self.prediction.is_some()
            || !self.clock.fast_gap(now.saturating_duration_since(previous))
        {
            return None;
        }
        // Move an occasional existing empty reply. Shorten the interval
        // only when the preceding accepted reports show a backlog.
        let backlog = self.queued >= 2 && self.last.is_some_and(|(at, _)| at == previous);
        let spacing = us(phase.cycle * if backlog { 3 } else { 6 });
        if self
            .shifted
            .is_some_and(|at| now.saturating_duration_since(at) < spacing)
        {
            return None;
        }
        self.shifted = Some(now);
        Some(phase.delay(phase.cycle))
    }

    pub fn delay(&self) -> Option<Duration> {
        self.prediction
            .as_ref()
            .map(Prediction::delay)
            .or_else(|| self.learned.map(|t| us(t.delay_us)))
    }

    pub fn submitted(&mut self, now: Instant, delay: Duration) {
        if let Some(trial) = &mut self.prediction {
            trial.sent = trial.sent.saturating_add(1);
            trial.last_sent = Some((
                now,
                ReplyTiming {
                    report_us: trial.phase.cycle,
                    interval_us: trial.period,
                    delay_us: delay.as_micros() as u32,
                },
            ));
        } else if let Some(interval_us) = self.clock.idle_period()
            && let Some(report_us) = self.clock.period()
            && delay >= us(interval_us - report_us)
        {
            // The first input can move the median. Remember the clock
            // that armed this reply, before that input becomes a sample.
            self.idle_sent = Some((
                now,
                ReplyTiming {
                    report_us,
                    interval_us,
                    delay_us: delay.as_micros() as u32,
                },
            ));
        } else if let Pacing::Testing { sent, phase, .. } = &mut self.pacing
            && self
                .shifted
                .is_some_and(|at| now.saturating_duration_since(at) < us(phase.cycle))
        {
            *sent = true;
        }
    }

    pub fn interrupt(&mut self) {
        self.retried_setup = false;
        self.last = None;
        self.pause = None;
        self.rejoin = None;
        self.slow = [None; 4];
        self.quick = 0;
        self.clock = Clock::default();
        self.queued = 0;
        self.shifted = None;
        self.prediction = None;
        self.idle_sent = None;
        if matches!(self.pacing, Pacing::Testing { .. }) {
            self.pacing = Pacing::Normal;
        }
    }

    pub fn reassociation(&mut self, now: Instant, last_wake: Instant) {
        // This can only corroborate the gap ending at the next delivered
        // report. It grants neither a wake nor a change of pacing.
        self.rejoin = Some((now, last_wake));
    }

    pub fn expire(&mut self, now: Instant) {
        self.retry_after.take_if(|end| now >= *end);
        if matches!(self.pacing, Pacing::Testing { until, .. } if now >= until) {
            self.pacing = Pacing::Cooling(now + COOLDOWN);
            self.pause = None;
        }
        if let Some(p) = &self.prediction
            && now.saturating_duration_since(p.start) >= ms(1500)
        {
            // A twitch can generate several fresh reports without a
            // sustained return. A timeout alone cannot disprove a timing.
            // Only predict() can invalidate it on repeated slow input.
            if p.phase.attempt == 0
                && self
                    .slow
                    .iter()
                    .flatten()
                    .filter(|s| s.corroborated)
                    .count()
                    < 2
            {
                self.prediction = None;
                self.slow = [None; 4];
            } else {
                self.rollback(now);
            }
        }
    }

    fn rollback(&mut self, now: Instant) {
        self.prediction = None;
        self.retry_after = Some(now + Duration::from_secs(1));
        self.slow = [None; 4];
    }

    pub fn report(&mut self, now: Instant, seq: u8, queued: bool, previous_wake: Instant) {
        self.expire(now);
        let last = self.last.replace((now, seq));
        self.check_cycle();
        // A rejoin immediately before the first report cannot be caught
        // by a report-to-report gap detector. A setup retry is similarly
        // useful before a second failure. Require real delivered input.
        if last.is_none()
            && let Some(phase) = self.phase()
        {
            let recent = self.rejoin.take().is_some_and(|(at, wake)| {
                now.saturating_duration_since(at) <= us(phase.cycle * 5)
                    && at.saturating_duration_since(wake) >= us(phase.cycle * 6)
            });
            if matches!(self.pacing, Pacing::Normal) && (recent || self.retried_setup) {
                self.try_phase(
                    now,
                    phase,
                    if recent {
                        " · initial rejoin"
                    } else {
                        " · setup retry"
                    },
                );
            }
        }
        self.retried_setup = false;
        let Some((prev, old)) = last else {
            self.rejoin = None;
            return;
        };
        let gap = now.saturating_duration_since(prev);
        // The input sequence wraps from 255 to 1, skipping zero.
        let advance = seq.wrapping_sub(old).saturating_sub(u8::from(seq < old));
        let quick = (ms(2)..ms(20)).contains(&gap) && (1..=3).contains(&advance);
        self.queued = if quick && queued && advance == 1 && self.clock.fast_gap(gap) {
            self.queued.saturating_add(1)
        } else {
            0
        };
        self.clock.report(gap, advance);
        self.pace(now, prev, advance, quick, previous_wake == prev);
        if matches!(self.pacing, Pacing::Normal)
            && (self.queued >= 4 || (self.queued >= 2 && self.clock.late()))
            && let Some(phase) = self.phase()
        {
            self.try_phase(now, phase, " · queued reports");
        }
        self.quick = if quick {
            self.quick.saturating_add(1)
        } else {
            0
        };
        self.resume(now, prev, previous_wake, advance, queued);
    }

    fn resume(
        &mut self,
        now: Instant,
        prev: Instant,
        previous_wake: Instant,
        advance: u8,
        queued: bool,
    ) {
        let gap = now.saturating_duration_since(prev);
        if self.quick >= 10
            && let Some(p) = self.prediction.take()
        {
            // The next fast wake can cancel every planned submission.
            // Resume active timing immediately either way. Only a recent
            // actual submission can teach the link a reusable delay.
            if let Some((sent, timing)) = p.last_sent
                && now.saturating_duration_since(sent) <= ms(250)
            {
                // Do not churn a stable profile on minute clock jitter.
                if timing.valid(true)
                    && self
                        .learned
                        .is_none_or(|t| t.delay_us.abs_diff(timing.delay_us) > t.report_us / 16)
                {
                    self.learned = Some(timing);
                }
            }
            self.slow = [None; 4];
        }
        // A saved offset can fail even when the controller never sets
        // More Data. Count a fresh report at the next measured idle wake
        // only if a reply was sent in this exact interval. An intervening
        // poll, a duplicate, or a quiet interval earns no credit.
        let missed = matches!(advance, 1 | 6..=10)
            && previous_wake == prev
            && self.prediction.as_ref().is_some_and(|p| {
                p.rechecking
                    && p.last_sent.is_some_and(|(at, _)| at > prev && at <= now)
                    && self
                        .clock
                        .idle_period()
                        .is_some_and(|period| gap.abs_diff(us(period)) <= us(p.phase.cycle / 2))
            });
        // One missed slow wake is still just one piece of evidence.
        // Only normalize it during an existing trial, with no intervening
        // poll and agreement from both the idle clock and input sequence.
        let interval = if (missed || (6..=10).contains(&advance)) && self.clock.slow_gap(gap) {
            Some((gap, advance))
        } else if self.prediction.is_some()
            && previous_wake == prev
            && (12..=20).contains(&advance)
            && let Some(cycle) = self.clock.period()
            && gap.abs_diff(us(cycle * u32::from(advance))) <= us(cycle)
            && self.clock.slow_period(gap).is_some()
            && self.clock.idle_period().is_some()
        {
            Some((gap / 2, advance.div_ceil(2)))
        } else {
            None
        };
        self.slow.rotate_left(1);
        self.slow[3] = interval.map(|(elapsed, _)| Slow {
            start: prev,
            us: elapsed.as_micros() as u32,
            corroborated: queued || missed,
        });
        if self.retry_after.is_none() {
            // The first report out of idle often has no More Data flag.
            // Accept that only on an already confirmed link. A short
            // pair may straddle the change from polls to real reports.
            let wake_gap = now.saturating_duration_since(previous_wake);
            if (queued || self.learned.is_some() || matches!(self.pacing, Pacing::Confirmed(_)))
                && self.prediction.is_none()
                && let Some(period) = self.clock.idle_period()
                && gap > us(period * 2)
                && (self.clock.slow_period(wake_gap).is_some() || self.clock.fast_gap(wake_gap))
                && let Some(mut phase) = self.wake_phase()
            {
                if let Some(lead) = self.retained_lead(period) {
                    phase.lead = lead;
                }
                self.slow = [None; 4];
                self.start_prediction(now, phase, period);
            } else if let Some((elapsed, ticks)) = interval {
                self.predict(now);
                if let Some(trial) = &mut self.prediction {
                    // The first wake after a proven offset can be later
                    // than the idle clock. Keep the lead, move the next
                    // submission by at most a quarter of one report cycle.
                    if missed && trial.sent == 1 && trial.phase.attempt == 0 {
                        let measured = elapsed.as_micros() as u32;
                        let step = trial.phase.cycle / 4;
                        if measured > trial.period + step {
                            trial.period += step;
                        }
                    }
                    trial.follow(elapsed, ticks);
                }
            }
        }
    }

    fn try_phase(&mut self, now: Instant, phase: Phase, reason: &'static str) {
        self.pause = None;
        self.restored = None;
        self.pacing = Pacing::Testing {
            phase,
            reason,
            until: now + us(phase.cycle * 750),
            start: now,
            quick: 0,
            sent: false,
        };
    }

    fn pace(&mut self, now: Instant, prev: Instant, advance: u8, quick: bool, silent: bool) {
        let rejoin = self.rejoin.take();
        let gap = now.saturating_duration_since(prev);
        if let Pacing::Cooling(until) = self.pacing {
            if now < until {
                return;
            }
            self.pacing = Pacing::Normal;
        }
        let Some(estimate) = self.phase() else {
            return;
        };
        if let Pacing::Testing {
            phase,
            quick: count,
            start,
            sent,
            ..
        } = &mut self.pacing
        {
            if quick {
                *count += 1;
            } else if gap >= ms(100) {
                *count = 0;
                *start = now;
            }
            // Require a real submission and sustained throughput. A rest
            // cannot promote a trial or expire a confirmed correction.
            if *sent
                && *count >= 320
                && now.saturating_duration_since(*start) <= us(phase.cycle * 375)
            {
                self.pacing = Pacing::Confirmed(*phase);
                self.pause = None;
            }
        }
        // Judge a silence in observed controller cycles. A rejoin can
        // precede the first returning poll, so check the last real wake
        // at that request as well as at the first delivered input.
        let cycle = us(estimate.cycle);
        let rejoined = rejoin.is_some_and(|(at, last_wake)| {
            last_wake == prev && at > prev && now.saturating_duration_since(at) <= cycle * 5
        });
        if self.quick < 6
            || !(silent || rejoined)
            || gap.abs_diff(cycle * u32::from(advance)) > cycle * 5 / 2
            || !(cycle * 12..=cycle * 36).contains(&gap)
        {
            return;
        }
        // Require stronger evidence when the radio might have been
        // scanning. Shorter absences need an actual rejoin. For longer
        // silences permit a pair of stalls even if the request was lost.
        if !rejoined && gap < cycle * 22 {
            return;
        }
        let corroborated = !self.every_wake() && rejoined;
        let window = if self.every_wake() {
            ms(2000)
        } else {
            ms(12000)
        };
        if !corroborated
            && self
                .pause
                .replace(now)
                .is_none_or(|first| now.saturating_duration_since(first) > window)
        {
            return;
        }
        self.pause = None;
        let next = match self.pacing {
            Pacing::Normal => Some(estimate),
            // A proven phase has now failed twice. Re-measure without
            // waiting for a full cooldown. The usual trial budget applies.
            Pacing::Confirmed(old) => {
                let mut fresh = estimate;
                if fresh.lead().abs_diff(old.lead()) < fresh.cycle / 16 {
                    fresh.attempt = 1;
                }
                Some(fresh)
            }
            Pacing::Testing {
                phase, sent: true, ..
            } => phase.next(),
            _ => None,
        };
        if let Some(phase) = next {
            self.try_phase(now, phase, " · input stall");
        } else {
            self.pacing = Pacing::Cooling(now + COOLDOWN);
        }
    }

    fn predict(&mut self, now: Instant) {
        let Some(estimate) = self.wake_phase() else {
            return;
        };
        let mut periods = [0; 4];
        let mut n = 0;
        let mut corroborated = 0;
        for sample in self.slow.iter().flatten() {
            if now.saturating_duration_since(sample.start) <= us(estimate.cycle * 38) {
                periods[n] = sample.us;
                n += 1;
                corroborated += usize::from(sample.corroborated);
            }
        }
        // Two corroborated slow intervals after actual timed replies
        // are evidence to try a neighbor during a measured return.
        let needed = if self.prediction.is_some() && self.clock.idle_period().is_some() {
            2
        } else {
            3
        };
        if n < needed || corroborated < 2 {
            return;
        }
        periods[..n].sort_unstable();
        let period = periods[(n - 1) / 2];
        if let Some(p) = &mut self.prediction {
            if usize::from(p.sent) >= needed {
                if let Some(next) = p.phase.next() {
                    // Slow polls and backlogged input can have different
                    // cadences. Recenter on current input for each trial.
                    self.learned = None;
                    p.period = period;
                    p.phase = next;
                    // The reply already on the air may have just
                    // succeeded. Keep its own timing only for this
                    // wake. A new submission replaces it immediately.
                    p.last_sent.take_if(|(sent, _)| {
                        now.saturating_duration_since(*sent) >= us(p.phase.cycle)
                    });
                    p.sent = 0;
                } else {
                    self.rollback(now);
                }
            }
            return;
        }
        self.start_prediction(now, estimate, period);
    }

    fn start_prediction(&mut self, now: Instant, phase: Phase, period: u32) {
        // With a reply already positioned during idle, input may resume
        // immediately. Credit only a submission just before this report.
        let last_sent = self.idle_sent.take().filter(|(sent, _)| {
            now.checked_duration_since(*sent)
                .is_some_and(|age| age < us(phase.cycle))
        });
        self.prediction = Some(Prediction {
            start: now,
            period,
            phase,
            sent: 0,
            rechecking: self.learned.is_some() && matches!(self.pacing, Pacing::Confirmed(_)),
            last_sent,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Stream {
        r: Recovery,
        at: Instant,
        seq: u8,
    }
    impl Stream {
        fn new() -> Self {
            let mut s = Self {
                r: Recovery::default(),
                at: Instant::now(),
                seq: 240,
            };
            for _ in 0..4 {
                s.r.wake(ms(8));
            }
            s.push(0, 1, false);
            s
        }
        fn push(&mut self, gap: u64, advance: u8, queued: bool) {
            let last = self.at;
            self.at += ms(gap);
            self.seq = ((u16::from(self.seq) - 1 + u16::from(advance)) % 255 + 1) as u8;
            self.r.report(self.at, self.seq, queued, last);
        }
        fn fast(&mut self, n: usize) {
            for _ in 0..n {
                self.push(8, 1, false);
            }
        }
        fn pause(&mut self) {
            self.fast(10);
            self.push(216, 27, false);
        }
    }

    fn with_completions(delays: &[u32]) -> Stream {
        let mut s = Stream::new();
        for (i, &delay) in delays.iter().enumerate() {
            s.fast(1);
            s.r.sent(i as u16, s.at);
            s.r.status(i as u16, true, s.at + us(delay));
        }
        s
    }

    #[test]
    fn fast_backlog_can_act_before_the_first_pause() {
        for (delays, count) in [
            (&[5690, 5500, 5790, 5680, 5730][..], 2),
            (&[2000, 2100, 5900, 1900, 2200][..], 4),
            (&[5600, 7300, 2900, 5000, 7200][..], 4),
            (&[][..], 4),
        ] {
            let mut s = with_completions(delays);
            s.fast(10);
            for _ in 0..6 {
                s.push(8, 1, true);
                s.fast(1);
            }
            assert!(!s.r.every_wake());
            for n in 1..=count {
                s.push(8, 1, true);
                assert_eq!(s.r.every_wake(), n == count);
            }
            assert!(s.r.active_delay(s.at + ms(8), s.at).is_some());
            s.fast(320);
            s.r.expire(s.at + ms(6000));
            assert!(!s.r.every_wake(), "cancelled timers cannot confirm a trial");
        }
    }

    #[test]
    fn an_initial_rejoin_needs_silence_a_clock_and_fresh_input() {
        let at = Instant::now();
        for (cycles, silence, age, expected) in [
            (0, 180, 18, false),
            (5, 8, 18, false),
            (5, 180, 80, false),
            (5, 180, 18, true),
        ] {
            let mut r = Recovery::default();
            for _ in 0..cycles {
                r.wake(ms(8));
            }
            r.reassociation(at + ms(silence), at);
            assert!(!r.every_wake());
            r.report(at + ms(silence + age), 1, false, at);
            assert_eq!(r.every_wake(), expected);
        }
        let mut r = Recovery::default();
        for _ in 0..5 {
            r.wake(ms(8));
        }
        r.retried_setup();
        assert!(!r.every_wake());
        r.report(at, 1, false, at);
        assert!(r.every_wake());
    }

    #[test]
    fn first_queued_input_after_measured_idle_predicts_the_next_wake() {
        let mut s = with_completions(&[5600; 6]);
        let delay = ms(61);
        let mut at = s.at;
        for i in 1..=9 {
            at += ms(65);
            s.r.wake(ms(65));
            assert_eq!(s.r.anticipate_idle(), i >= 3);
            assert!(!s.r.every_wake());
            assert_eq!(s.r.delay(), None);
        }
        assert_eq!(s.r.slow_delay(ms(65), false), Some(delay));
        at += ms(65);
        s.r.report(at, 80, true, at - ms(65));
        assert_eq!(s.r.delay(), Some(delay));
        assert!(!s.r.slow_wake(ms(8), false));
        // A short pair of reports need not mean the queue is drained.
        s.r.wake(ms(8));
        assert_eq!(s.r.slow_delay(ms(8), false), Some(delay));
        s.r.report(at + ms(8), 81, true, at);
        s.r.submitted(at + ms(8) + delay, delay);
        s.r.report(at + ms(73), 89, false, at + ms(8));
        for n in 1..=10 {
            s.r.wake(ms(8));
            let prev = at + ms(73 + (n - 1) * 8);
            s.r.report(prev + ms(8), 89 + n as u8, false, prev);
        }
        assert_eq!(s.r.delay(), Some(delay));
        assert!(!s.r.anticipate_idle());
    }

    #[test]
    fn a_confirmed_link_can_predict_on_the_first_unflagged_report_after_rest() {
        for (confirmed, wake, expected) in [
            (false, 65, false),
            (true, 65, true),
            (true, 8, true),
            (true, 130, true),
            (true, 160, false),
        ] {
            let mut s = with_completions(&[5800; 6]);
            if confirmed {
                s.pause();
                s.pause();
                let delay = s.r.active_delay(s.at + ms(8), s.at).unwrap();
                s.r.submitted(s.at + ms(8) + delay, delay);
                s.fast(320);
                assert!(matches!(s.r.pacing, Pacing::Confirmed(_)));
            }
            for _ in 0..9 {
                s.r.wake(ms(65));
                s.at += ms(65);
            }
            s.r.wake(ms(wake));
            s.r.report(s.at + ms(wake), 80, false, s.at);
            assert_eq!(s.r.delay(), expected.then_some(us(60_800)));
            if expected {
                assert_eq!(s.r.slow_delay(ms(wake), false), s.r.delay());
            }
        }
    }

    #[test]
    fn early_prediction_needs_real_submissions_to_change_phase() {
        let mut s = with_completions(&[5800; 6]);
        for _ in 0..9 {
            s.r.wake(ms(65));
            s.at += ms(65);
        }
        s.push(65, 8, true);
        for _ in 0..3 {
            s.push(65, 8, true);
            assert_eq!(s.r.delay(), Some(us(60_800)));
        }
        for _ in 0..2 {
            s.r.submitted(s.at + us(60_800), us(60_800));
            s.push(65, 8, true);
        }
        assert_eq!(s.r.delay(), Some(us(61_850)));
        s.r.expire(s.at + ms(1500));
        assert!(s.r.delay().is_none());
    }

    #[test]
    fn a_shorter_input_clock_cannot_starve_the_slow_timer() {
        // At the second return the idle estimate shifted to 66.188 ms.
        // The resulting 64.004 ms timer lost a race to the next reports.
        let mut s = Stream::new();
        let phase = Phase {
            cycle: 7960,
            lead: 2912,
            attempt: 1,
        };
        s.r.start_prediction(s.at, phase, 66_188);
        assert_eq!(s.r.delay(), Some(us(64_004)));
        let mut sent = 0;
        for gap in [62_726, 63_916, 63_958, 64_059, 64_032, 63_956] {
            let previous = s.at;
            let delay = s.r.delay().unwrap();
            if delay < us(gap) {
                s.r.submitted(s.at + delay, delay);
                sent += 1;
            }
            s.at += us(gap);
            s.r.wake(us(gap));
            s.seq = ((u16::from(s.seq) + 7) % 255 + 1) as u8;
            s.r.report(s.at, s.seq, false, previous);
            assert!(s.r.delay().unwrap() + ms(2) < us(64_000));
        }
        assert_eq!(sent, 5);
        // Detect the risk before a cancellation when the measured fast
        // sequence predicts the new period despite an older slow poll.
        s.r.start_prediction(s.at, phase, 66_188);
        s.r.prediction.as_mut().unwrap().follow(us(66_196), 8);
        assert_eq!(s.r.delay(), Some(us(8 * 7960 - 2184)));
    }

    #[test]
    fn immediate_motion_releases_the_trial_and_only_credits_a_recent_idle_reply() {
        for (age, expected) in [(None, false), (Some(68), false), (Some(3), true)] {
            let mut s = with_completions(&[5800; 6]);
            for _ in 0..9 {
                s.r.wake(ms(65));
                s.at += ms(65);
            }
            if let Some(age) = age {
                s.r.submitted(s.at + ms(65) - ms(age), ms(62));
            }
            s.push(65, 8, true);
            assert!(s.r.prediction.is_some());
            s.fast(10);
            assert!(s.r.prediction.is_none());
            assert_eq!(s.r.delay(), expected.then_some(ms(62)));
            assert!(s.r.retry_after.is_none());
        }
    }

    #[test]
    fn a_skipped_wake_counts_once_only_in_a_live_matching_trial() {
        for (advance, intervening, expected) in [
            (16, false, true),
            (16, true, false),
            (12, false, false),
            (1, false, false),
        ] {
            let mut s = with_completions(&[5800; 6]);
            for _ in 0..9 {
                s.r.wake(ms(65));
                s.at += ms(65);
            }
            s.push(65, 8, true);
            for gap in [129_232, 128_085] {
                let delay = s.r.delay().unwrap();
                s.r.submitted(s.at + delay, delay);
                let prev = s.at;
                s.at += us(gap);
                s.seq = ((u16::from(s.seq) - 1 + advance) % 255 + 1) as u8;
                let wake = if intervening { prev + ms(64) } else { prev };
                s.r.report(s.at, s.seq, true, wake);
                let p = s.r.prediction.as_ref().unwrap();
                assert_eq!(p.phase.attempt, u8::from(expected && gap == 128_085));
                assert!(p.delay() < ms(64));
            }
        }
        let mut s = Stream::new();
        s.fast(12);
        for _ in 0..8 {
            s.push(128, 16, true);
        }
        assert!(s.r.prediction.is_none());
    }

    #[test]
    fn an_isolated_stick_change_does_not_erase_a_proven_delay() {
        let mut s = with_completions(&[5800; 6]);
        s.r.learned = Some(ReplyTiming {
            report_us: 8000,
            interval_us: 65000,
            delay_us: 61000,
        });
        for _ in 0..9 {
            s.r.wake(ms(65));
            s.at += ms(65);
        }
        s.push(65, 8, true);
        assert!(s.r.prediction.is_some());
        s.r.expire(s.at + ms(1600));
        assert!(s.r.prediction.is_none());
        assert_eq!(s.r.delay(), Some(ms(61)));
        assert!(s.r.retry_after.is_none());
    }

    #[test]
    fn a_brief_burst_during_rest_can_expire_without_erasing_the_restored_timing() {
        // Five fresh reports, only one changed stick position, then
        // quiet again. The actual return was over three seconds later.
        let mut s = with_completions(&[5700; 6]);
        s.r.restore(saved());
        for _ in 0..9 {
            s.r.wake(ms(65));
            s.at += ms(65);
        }
        s.push(65, 8, false);
        s.fast(4);
        assert!(s.r.prediction.is_some());
        s.r.expire(s.at + ms(1500));
        assert!(s.r.prediction.is_none());
        assert!(s.r.retry_after.is_none());
        assert_eq!(s.r.timings(), saved());
        for _ in 0..50 {
            s.r.wake(ms(65));
            s.at += ms(65);
        }
        assert!(s.r.return_window(s.at + ms(65)).is_some());
        s.push(65, 8, false);
        assert_eq!(s.r.delay(), Some(us(61600)));
    }

    #[test]
    fn the_first_fast_window_follows_live_transmit_time_and_bounds_the_advance() {
        for (completion, expected) in [(5300, 3600), (5700, 3300), (7600, 2600)] {
            let mut s = with_completions(&[completion; 6]);
            s.r.restore(saved());
            for _ in 0..9 {
                s.r.wake(ms(65));
                s.at += ms(65);
            }
            let at = s.at + ms(65);
            assert_eq!(s.r.return_window(at), Some((at + us(expected), at + ms(8))));
            assert_eq!(s.r.timings(), saved());
            assert_eq!(s.r.slow_delay(ms(65), false), Some(us(61600)));
        }
    }

    #[test]
    fn an_immediate_return_keeps_the_clock_of_the_reply_already_sent() {
        let mut s = with_completions(&[5700; 6]);
        s.r.restore(Timings {
            active: saved().active,
            idle: None,
        });
        for period in [65928, 65928, 65535, 65535, 65928] {
            s.r.wake(us(period));
            s.at += us(period);
        }
        let delay = s.r.slow_delay(us(65928), false).unwrap();
        s.r.submitted(s.at + delay, delay);
        s.r.wake(us(65535));
        assert_eq!(s.r.clock.idle_period(), Some(65535));
        s.r.report(s.at + us(65535), 80, false, s.at);
        s.at += us(65535);
        s.seq = 80;
        s.fast(10);
        let timing = s.r.timings().idle.unwrap();
        assert_eq!(timing.interval_us, 65928);
        assert_eq!(us(timing.delay_us), delay);
    }

    #[test]
    fn idle_polls_alone_or_a_scan_do_not_preempt_normal_input() {
        let mut r = Recovery::default();
        for _ in 0..12 {
            r.wake(ms(8));
        }
        for _ in 0..12 {
            r.wake(ms(65));
        }
        assert_eq!(r.slow_delay(ms(65), false), None);
        let mut s = with_completions(&[5700; 7]);
        for gap in [145, 169, 140, 161, 50] {
            s.r.wake(ms(gap));
        }
        assert!(!s.r.anticipate_idle());
        s.r.report(s.at + ms(700), 98, true, s.at + ms(650));
        assert_eq!(s.r.delay(), None);
    }

    #[test]
    fn cadence_and_completion_are_measured_per_link() {
        for (period, completion, lead) in [
            (8000, 2100, 1400),
            (8000, 5400, 3800),
            (7000, 4200, 2800),
            (10000, 0, 5000),
        ] {
            let mut recovery = Recovery::default();
            let mut now = Instant::now();
            for seq in 0..12 {
                now += us(period);
                recovery.wake(us(period));
                if completion != 0 {
                    recovery.sent(seq, now);
                    recovery.status(seq, true, now + us(completion));
                }
            }
            assert_eq!(recovery.next_poll(us(period)), Some(us(period - lead)));
            assert_eq!(recovery.slow_delay(us(8 * period), false), None);
            assert!(!recovery.every_wake());
            assert_eq!(recovery.delay(), None);
            recovery.report(now, 1, false, now - us(period));
            for seq in [9, 17, 25] {
                let prev = now;
                now += us(8 * period);
                recovery.wake(now - prev);
                recovery.report(now, seq, true, prev);
            }
            assert_eq!(recovery.delay(), Some(us(8 * period - lead)));
            assert!(!recovery.every_wake());
            assert_eq!(Recovery::default().next_poll(us(period)), None);
        }
    }

    #[test]
    fn a_scan_burst_with_real_sequence_progress_does_not_change_pacing() {
        let mut s = Stream::new();
        for gap in [144, 152, 160, 168].into_iter().cycle().take(36) {
            s.fast(40);
            s.push(gap, (gap / 8) as u8, true);
        }
        assert!(!s.r.every_wake());
        assert_eq!(s.r.delay(), None);
    }

    #[test]
    fn observed_shorter_stalls_and_rejoin_before_a_returning_poll() {
        let mut s = Stream::new();
        for gap in [178, 177] {
            s.fast(40);
            s.push(gap, 22, false);
        }
        assert!(s.r.every_wake());
        for intervening in [false, true] {
            let mut s = Stream::new();
            s.fast(12);
            let prev = s.at;
            s.r.reassociation(
                prev + ms(142),
                if intervening { prev + ms(95) } else { prev },
            );
            assert!(!s.r.every_wake());
            s.r.report(prev + ms(160), 18, false, prev + ms(152));
            assert_eq!(s.r.every_wake(), !intervening);
        }
    }

    #[test]
    fn active_phase_search_needs_submissions_and_stops_after_both_neighbors() {
        let mut s = Stream::new();
        s.pause();
        s.pause();
        for expected in [4000, 5000, 3000] {
            let delay = s.r.active_delay(s.at + ms(8), s.at).unwrap();
            assert_eq!(delay, us(expected));
            s.r.submitted(s.at + ms(8) + delay, delay);
            s.pause();
            s.pause();
        }
        assert!(!s.r.every_wake());
        s.pause();
        s.pause();
        assert!(!s.r.every_wake());
    }

    #[test]
    fn repeated_active_stalls_need_fast_input_silence_and_clock_progress() {
        let mut s = Stream::new();
        // The original pad's isolated 50 ms outlier, off-channel gaps
        // and occasional button presses should leave pacing alone.
        for gap in [50, 155, 166, 202, 208] {
            s.fast(12);
            s.push(gap, 1, false);
        }
        for _ in 0..3 {
            s.fast(10);
            s.at += ms(216);
            s.seq = ((u16::from(s.seq) + 26) % 255 + 1) as u8;
            s.r.report(s.at, s.seq, false, s.at - ms(8));
        }
        s.pause();
        assert!(!s.r.every_wake());
        s.push(13000, 1, false);
        s.pause();
        assert!(!s.r.every_wake());
        s.pause();
        assert!(s.r.every_wake());
        assert!(s.r.delay().is_none());
        let delay = s.r.active_delay(s.at + ms(8), s.at).unwrap();
        s.r.submitted(s.at + ms(8) + delay, delay);
        s.fast(320);
        s.r.expire(s.at + ms(9000));
        assert!(s.r.every_wake());
        s.pause();
        s.fast(320);
        s.pause();
        assert!(s.r.every_wake());
        for _ in 0..4 {
            s.push(8, 1, true);
        }
        assert_eq!(
            s.r.active_delay(s.at + ms(8), s.at),
            Some(Duration::from_micros(4000))
        );
        s.push(8, 1, true);
        assert_eq!(s.r.active_delay(s.at + ms(8), s.at), None);
        s.pause();
        assert!(s.r.timings().active.is_none());
        assert!(matches!(s.r.pacing, Pacing::Testing { .. }));
        s.pause();
        s.pause();
        assert!(!s.r.every_wake());
    }

    #[test]
    fn unqueued_input_gets_occasional_alignment_only_after_stalls() {
        let mut s = Stream::new();
        s.fast(40);
        assert_eq!(s.r.active_delay(s.at + ms(8), s.at), None);
        s.pause();
        s.pause();
        let mut shifts = 0;
        for _ in 0..320 {
            if let Some(delay) = s.r.active_delay(s.at + ms(8), s.at) {
                assert_eq!(delay, Duration::from_micros(4000));
                shifts += 1;
            }
            s.fast(1);
        }
        assert_eq!(shifts, 54);
        // A sequence of cancelled timers cannot confirm a trial.
        s.r.expire(s.at + ms(3500));
        assert!(!s.r.every_wake());
        s.at += ms(14000);
        s.pause();
        s.pause();
        let previous = s.at;
        s.fast(1);
        let delay = s.r.active_delay(s.at, previous).unwrap();
        s.r.submitted(s.at + delay, delay);
        s.fast(320);
        s.at += ms(20000);
        s.r.expire(s.at);
        assert!(s.r.every_wake());
        assert_eq!(
            s.r.slow_delay(ms(65), false),
            Some(Duration::from_micros(61000))
        );
        assert_eq!(s.r.slow_delay(ms(40), false), None);
    }

    #[test]
    fn idle_motion_and_unconfirmed_trials_do_not_latch() {
        let mut s = Stream::new();
        for _ in 0..25 {
            s.push(65, 1, true);
        }
        for _ in 0..25 {
            s.push(64, 8, false);
        }
        s.fast(4);
        s.push(67, 8, true);
        s.push(66, 8, true);
        s.fast(25);
        assert_eq!(s.r.delay(), None);
        s.pause();
        s.pause();
        s.r.expire(s.at + ms(6000));
        assert!(!s.r.every_wake());
        for _ in 0..3 {
            s.push(64, 8, true);
        }
        assert!(s.r.delay().is_some());
        s.fast(12); // no prediction was actually submitted
        s.r.expire(s.at + ms(1600));
        assert_eq!(s.r.delay(), None);
    }

    #[test]
    fn backlog_uses_three_of_four_real_reports_and_measured_period() {
        let mut s = Stream::new();
        s.push(66, 8, true);
        s.push(66, 8, false);
        s.push(8, 1, true);
        s.push(65, 8, true);
        assert_eq!(s.r.delay(), Some(ms(62)));
        assert!(!s.r.every_wake());
        s.r.submitted(s.at + ms(62), ms(62));
        s.push(65, 8, false);
        s.fast(10);
        assert!(s.r.prediction.is_none());
        assert_eq!(s.r.delay(), Some(ms(62)));
        s.r.expire(s.at + ms(20000));
        assert_eq!(s.r.delay(), Some(ms(62)));
    }

    #[test]
    fn prediction_search_is_bounded_and_failed_attempts_roll_back() {
        let mut s = Stream::new();
        assert!(!s.r.every_wake());
        for _ in 0..3 {
            s.push(64, 8, true);
        }
        for delay in [60000, 61000, 59000] {
            assert_eq!(s.r.delay(), Some(Duration::from_micros(delay)));
            for _ in 0..3 {
                s.r.submitted(s.at + ms(60), ms(60));
                s.push(64, 8, true);
            }
        }
        assert!(s.r.delay().is_none());
        for _ in 0..5 {
            s.push(64, 8, true);
        }
        assert!(s.r.delay().is_none());
    }
    fn saved() -> Timings {
        Timings {
            active: Some(ReplyTiming {
                report_us: 8000,
                interval_us: 8000,
                delay_us: 3600,
            }),
            idle: Some(ReplyTiming {
                report_us: 8000,
                interval_us: 65000,
                delay_us: 61600,
            }),
        }
    }

    #[test]
    fn restored_active_needs_a_live_clock_and_recalibrates_on_recurring_stalls() {
        let mut s = Stream::new();
        s.r.interrupt();
        s.r.restore(saved());
        assert!(!s.r.every_wake());
        assert_eq!(s.r.slow_delay(ms(65), false), None);
        s.fast(5);
        assert_eq!(s.r.active_delay(s.at + ms(8), s.at), Some(us(3600)));
        s.pause();
        assert_eq!(s.r.timings(), saved());
        s.pause();
        assert!(s.r.timings().active.is_none());
        assert_eq!(s.r.timings().idle, saved().idle);
        let shift = s.r.active_delay(s.at + ms(8), s.at).unwrap();
        assert_ne!(shift, us(3600));
        s.r.submitted(s.at + ms(8) + shift, shift);
        s.fast(320);
        let current = s.r.timings();
        assert_eq!(us(current.active.unwrap().delay_us), shift);
        assert_eq!(current.idle, saved().idle);
    }

    #[test]
    fn restored_idle_survives_quiet_and_relearns_without_resetting_active() {
        let mut s = Stream::new();
        s.r.restore(saved());
        s.fast(16);
        s.r.expire(s.at + ms(30000));
        for _ in 0..9 {
            s.r.wake(ms(65));
            s.at += ms(65);
        }
        assert_eq!(s.r.slow_delay(ms(65), false), Some(us(61600)));
        s.push(65, 8, true);
        for _ in 0..2 {
            s.r.submitted(s.at + us(61600), us(61600));
            s.push(65, 8, true);
        }
        assert_eq!(s.r.timings().active, saved().active);
        assert!(s.r.timings().idle.is_none());
        let delay = s.r.delay().unwrap();
        assert_ne!(delay, us(61600));
        s.r.submitted(s.at + delay, delay);
        s.push(65, 8, false);
        s.fast(10);
        assert_eq!(us(s.r.timings().idle.unwrap().delay_us), delay);
    }

    #[test]
    fn real_period_change_discards_the_old_clock_without_treating_jitter_as_drift() {
        let mut s = Stream::new();
        s.r.restore(saved());
        s.fast(16);
        for _ in 0..3 {
            s.push(12, 1, false);
        }
        assert_eq!(s.r.timings(), saved());
        for _ in 0..6 {
            s.push(12, 1, false);
        }
        assert_eq!(s.r.timings(), Timings::default());
        assert!(!s.r.every_wake());
        for cycle in [0, 1, 1999, 20_000, u32::MAX] {
            let t = ReplyTiming {
                report_us: cycle,
                interval_us: cycle,
                delay_us: cycle / 2,
            };
            assert!(!t.valid(false) && !t.valid(true));
        }
    }
    #[test]
    fn saved_offset_tracks_a_late_return_without_waiting_for_more_data() {
        // Replay the first two Linux report gaps of the 595 ms return.
        for (advance, intervening, submitted, adjusts) in [
            (8, false, true, true),
            (1, false, true, true),
            (8, true, true, false),
            (8, false, false, false),
            (0, false, true, false),
        ] {
            let mut s = Stream::new();
            s.r.restore(saved());
            s.fast(16);
            for _ in 0..9 {
                s.r.wake(ms(65));
                s.at += ms(65);
            }
            s.push(65, 8, false);
            for (n, gap) in [67481, 67197].into_iter().enumerate() {
                let delay = s.r.delay().unwrap();
                if submitted {
                    s.r.submitted(s.at + delay, delay);
                }
                let before = s.at;
                s.at += us(gap);
                s.seq = s.seq.wrapping_add(advance);
                s.r.wake(us(gap));
                s.r.report(
                    s.at,
                    s.seq,
                    false,
                    if intervening { before + ms(8) } else { before },
                );
                assert_eq!(s.r.timings().active, saved().active);
                assert_eq!(s.r.timings().idle.is_none(), adjusts && n == 1);
                if n == 0 && adjusts {
                    // An eight-step sequence establishes an earlier
                    // deadline than the wall clock alone.
                    let expected = if advance == 8 {
                        us(60_600)
                    } else {
                        delay + ms(2)
                    };
                    assert_eq!(s.r.delay(), Some(expected));
                }
            }
        }
    }
    #[test]
    fn a_slow_clock_shift_keeps_the_measured_lead_and_ignores_small_jitter() {
        for (period, expected) in [(65_200, 61_600), (63_100, 59_700), (66_400, 63_000)] {
            let mut s = Stream::new();
            s.r.restore(saved());
            s.fast(10);
            for _ in 0..9 {
                s.r.wake(us(period));
                s.at += us(period);
            }
            assert_eq!(s.r.slow_delay(us(period), false), Some(us(expected)));
            assert_eq!(s.r.slow_delay(us(period * 2), false), Some(us(expected)));
            s.push(65, 8, false);
            assert_eq!(s.r.delay(), Some(us(expected)));
            assert_eq!(s.r.timings(), saved());
        }
    }
    #[test]
    fn fast_return_credits_the_submitted_offset_instead_of_the_unsent_neighbor() {
        // End of the second MT7922 return. The next ten reports
        // supersede the new timer before it can send anything.
        let mut s = Stream::new();
        s.fast(12);
        let mut initial = saved();
        initial.idle = Some(ReplyTiming {
            report_us: 7971,
            interval_us: 66171,
            delay_us: 62163,
        });
        s.r.restore(initial);
        for _ in 0..9 {
            s.r.wake(us(64938));
            s.at += us(64938);
        }
        s.push(65, 8, true);
        let prior = s.r.delay().unwrap();
        assert_eq!(prior, us(60930));
        for gap in [74400, 65682] {
            let prev = s.at;
            s.r.submitted(prev + prior, prior);
            s.at += us(gap);
            s.seq = s.seq.wrapping_add(8);
            s.r.wake(us(gap));
            s.r.report(s.at, s.seq, true, prev);
        }
        assert_ne!(s.r.delay(), Some(prior));
        assert!(s.r.timings().idle.is_none());
        s.fast(10);
        let confirmed = s.r.timings().idle.unwrap();
        assert_eq!(us(confirmed.delay_us), prior);
        assert_eq!(confirmed.interval_us, 64938);
    }
}
