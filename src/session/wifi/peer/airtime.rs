// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Measure input during stereo playback. Generic radios can compare the
//! normal schedule with a brief wait for a transmission to complete.
//! All state belongs to the current stream. Do not apply a result to a
//! different controller, association, audio endpoint or radio.
use super::Peer;
use crate::{
    audio::INTERVAL,
    session::{Client, Clients, diagnostics::Reception},
    status::AudioDelivery,
};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_millis(96);
const MIN_TRIGGER_REPORTS: u32 = 32;
// Yield at most a quarter of one 8 ms period on this real wake.
const MAX_HOLD: Duration = Duration::from_millis(2);

#[derive(Default, Clone, Copy)]
struct Input {
    reports: u32,
    fast: u32,
    late: u32,
    longest: Duration,
}

impl Input {
    // Sparse button presses and a steady slower controller clock should not
    // look like a fast pad losing input windows during continuous movement.
    fn delayed(self) -> bool {
        self.reports >= MIN_TRIGGER_REPORTS
            && self.fast >= 12
            && self.late >= 6
            && self.late * 8 >= self.reports
            && self.longest < IDLE
    }

    fn preserved(self, before: Self) -> bool {
        // A report can land on either side of a window boundary.
        self.reports + 1 >= before.reports
            && self.late <= before.late + 1
            && self.longest <= before.longest + INTERVAL
    }

    fn improved(self, before: Self) -> bool {
        self.reports * 10 >= before.reports * 11 && self.late < before.late
    }
}

struct Player {
    id: u8,
    association: Instant,
    delivered: u64,
    last: Instant,
    current: Input,
    before: Input,
}

impl Player {
    fn new(id: u8, c: &Client, now: Instant) -> Self {
        Self {
            id,
            association: c.last_association,
            delivered: c.rx_stats.report_count(),
            last: now,
            current: Input::default(),
            before: Input::default(),
        }
    }

    fn sample(&mut self, start: Instant, now: Instant, rx: &Reception) -> bool {
        let count = rx.report_count();
        if count == self.delivered {
            return true;
        }
        let previous = std::mem::replace(&mut self.delivered, count);
        // Tick, control and audio work can run between input delivery and
        // this check. Never time reports from that later poll or guess at
        // the gaps within a batch of reports.
        let Some(at) = rx.last_report() else {
            return false;
        };
        if count.checked_sub(previous) != Some(1) || at < self.last.max(start) || at > now {
            return false;
        }
        if self.current.reports == 0 && self.before.reports == 0 {
            self.current.longest = at - start;
        } else {
            let gap = at - self.last;
            self.current.fast += u32::from((INTERVAL / 2..INTERVAL * 3 / 2).contains(&gap));
            self.current.late += u32::from(gap >= INTERVAL * 2);
            self.current.longest = self.current.longest.max(gap);
        }
        self.current.reports += 1;
        self.last = at;
        true
    }

    fn changed(&self, now: Instant) -> bool {
        // Only the trigger needs fast input. Protect every measured pad
        // against a gap longer than its own baseline, including slow pads.
        if self.before.reports == 0 {
            return self.current.reports >= 2;
        }
        self.current
            .longest
            .max(now.saturating_duration_since(self.last))
            > self.before.longest + INTERVAL
    }
}

// The adjustable preset keeps both driver slots. Measure the competing
// gamepad separately from a timing comparison, which needs opportunities
// to withhold a second transmission and changes how wakes are processed.
pub(super) struct RateInput {
    player: Player,
    start: Instant,
}

impl RateInput {
    fn new(id: u8, c: &Client, now: Instant) -> Self {
        Self {
            player: Player::new(id, c, now),
            start: now,
        }
    }

    fn update(&mut self, id: u8, c: &Client, now: Instant) {
        let p = &mut self.player;
        let elapsed = now.saturating_duration_since(self.start);
        if p.id != id
            || p.association != c.last_association
            || elapsed >= WINDOW + INTERVAL * 2
            || !p.sample(self.start, now, &c.rx_stats)
        {
            *self = Self::new(id, c, now);
            return;
        }
        let silence = now.saturating_duration_since(p.last);
        if silence >= IDLE || p.current.longest >= IDLE {
            p.before = Input::default();
        }
        if elapsed >= WINDOW {
            p.current.longest = p.current.longest.max(silence);
            p.before = std::mem::take(&mut p.current);
            self.start = now;
        }
    }

    pub(super) fn competing(&self, now: Instant, trying: bool) -> bool {
        let p = &self.player;
        // Once the rate has changed, faster input is a good outcome.
        // Silence or a newly associated controller cannot sustain a retry.
        now.saturating_duration_since(p.last) < IDLE
            && p.before.longest < IDLE
            && (p.before.delayed() || trying && p.before.reports >= MIN_TRIGGER_REPORTS)
    }
}

#[derive(Default, Clone, Copy)]
struct Sound {
    acked: u64,
    dropped: u64,
    failed: u64,
    late: u32,
    total: Duration,
}

impl Sound {
    fn within_budget(self, before: Self) -> bool {
        self.dropped <= before.dropped && self.failed <= before.failed && self.late <= before.late
    }

    fn mean(self) -> Duration {
        // Called only for windows with at least 120 matched successes.
        self.total / (self.acked + self.failed) as u32
    }
}

#[derive(Clone, Copy)]
struct Hold {
    wake: Instant,
    expires: Instant,
}

pub(super) struct Comparison {
    players: Vec<Player>,
    start: Instant,
    audio: AudioDelivery,
    before: Option<Sound>,
    opportunities: u32,
    held: Option<Hold>,
    deferred: Option<(u16, Instant)>,
    total: Duration,
    late: u32,
    missing: bool,
    cooldown: Option<Instant>,
}

impl Comparison {
    fn new(now: Instant, clients: &Clients, audio: AudioDelivery) -> Self {
        Self {
            players: clients
                .0
                .iter()
                .map(|(&id, c)| Player::new(id, c, now))
                .collect(),
            start: now,
            audio,
            before: None,
            opportunities: 0,
            held: None,
            deferred: None,
            total: Duration::ZERO,
            late: 0,
            missing: false,
            cooldown: None,
        }
    }

    pub(super) fn completion(&mut self, seq: u16, sent: Instant, now: Instant, acked: bool) {
        // Moving a wait from the driver to Xax must not make the same
        // packet appear faster. Include it in both mean and late counts.
        let start = self
            .deferred
            .take_if(|(s, _)| *s == seq)
            .map_or(sent, |(_, at)| at);
        let delay = now.saturating_duration_since(start);
        self.total += delay;
        self.late += u32::from(delay >= INTERVAL * 2);
        if !acked && self.held.is_some() {
            self.revert(now);
        }
    }

    pub(super) fn submitted(&mut self, seq: u16) {
        if let Some(hold) = self.held.take()
            && self.before.is_some()
            && self.deferred.replace((seq, hold.wake)).is_some()
        {
            // A second deferral outlived the first one's feedback.
            self.missing();
        }
    }

    pub(super) fn missing(&mut self) {
        self.missing = true;
    }

    // Only count real wakes that could have sent a second stereo frame.
    pub(super) fn opportunity(&mut self, now: Instant, expires: Instant) -> bool {
        // A new real wake can always take the queued period immediately.
        if self.held.is_some() {
            return false;
        }
        self.opportunities += 1;
        if self.before.is_none()
            || self.missing
            || now.saturating_duration_since(self.start) >= WINDOW
        {
            return false;
        }
        self.held = Some(Hold { wake: now, expires });
        true
    }

    // Retain only the transmission already allowed on this wake. It
    // belongs to this period, never to its replacement or a later wake.
    pub(super) fn release(
        &mut self,
        now: Instant,
        last_wake: Instant,
        expires: Instant,
        confirmed: bool,
    ) -> Option<Instant> {
        let hold = self.held?;
        if hold.wake != last_wake || hold.expires != expires || now >= hold.wake + INTERVAL {
            self.cancel_hold(now);
            return None;
        }
        if confirmed || self.before.is_none() {
            return Some(now);
        }
        let due = hold.wake + MAX_HOLD;
        if now >= due {
            self.revert(now);
        }
        Some(due)
    }

    pub(super) fn cancel_hold(&mut self, now: Instant) {
        if self.held.take().is_some() {
            self.revert(now);
        }
    }

    fn update(
        &mut self,
        id: u8,
        now: Instant,
        clients: &Clients,
        audio: AudioDelivery,
        fresh: bool,
    ) {
        if let Some(until) = self.cooldown {
            if now >= until {
                *self = Self::new(now, clients, audio);
            }
            return;
        }
        if self.players.len() != clients.0.len() {
            *self = Self::new(now, clients, audio);
            return;
        }
        for (p, (&slot, c)) in self.players.iter_mut().zip(&clients.0) {
            if p.id != slot || p.association != c.last_association {
                *self = Self::new(now, clients, audio);
                return;
            }
            if !p.sample(self.start, now, &c.rx_stats) {
                self.missing = true;
            }
        }
        let elapsed = now.saturating_duration_since(self.start);
        let sound = Sound {
            acked: audio.stereo_acked.saturating_sub(self.audio.stereo_acked),
            dropped: audio.dropped().saturating_sub(self.audio.dropped()),
            failed: audio
                .stereo_unacked
                .saturating_sub(self.audio.stereo_unacked),
            late: self.late,
            total: self.total,
        };
        // Stop on the first excess loss or late completion, stale feedback
        // or a break in the input that qualified the trial.
        if let Some(before) = self.before
            && (!fresh
                || self.missing
                || !sound.within_budget(before)
                || self.players.iter().any(|p| p.changed(now)))
        {
            self.revert(now);
            return;
        }
        if elapsed < WINDOW {
            return;
        }
        let sent = audio.submitted.saturating_sub(self.audio.submitted);
        // Require continuous 48 kHz playback with near-complete feedback.
        // Two completions can straddle a sample boundary.
        let comparable = elapsed < WINDOW + INTERVAL * 2
            && fresh
            && !self.missing
            && self.opportunities >= 8
            && audio.oversized == self.audio.oversized
            && (120..=130).contains(&(sent + sound.dropped))
            && sound.acked >= 120
            && sound.acked + sound.failed + 2 >= sent;
        // The poll loop can finish just after the second boundary.
        for p in &mut self.players {
            p.current.reports = (p.current.reports as f64 / elapsed.as_secs_f64()).round() as u32;
            p.current.longest = p.current.longest.max(now.saturating_duration_since(p.last));
        }
        if let Some(before) = self.before {
            // Keep comparing against the original window, even after a win.
            // A faster controller must not mask a slowdown on another pad.
            let better = self
                .players
                .iter()
                .any(|p| p.id != id && p.before.delayed() && p.current.improved(p.before));
            if !comparable
                || sound.acked + 2 < before.acked
                // Allow for the two reports at the window edges.
                || sound.mean() > before.mean() + INTERVAL / 32
                || !better
                || self
                    .players
                    .iter()
                    .any(|p| p.before.reports != 0 && !p.current.preserved(p.before))
            {
                self.revert(now);
                return;
            }
        } else if comparable
            && self
                .players
                .iter()
                .any(|p| p.id != id && p.current.delayed())
        {
            for p in &mut self.players {
                p.before = p.current;
            }
            self.before = Some(sound);
        }
        for p in &mut self.players {
            p.current = Input::default();
        }
        self.start = now;
        self.audio = audio;
        self.total = Duration::ZERO;
        self.late = 0;
        self.missing = false;
        self.opportunities = 0;
    }

    fn revert(&mut self, now: Instant) {
        self.before = None;
        // A real wake already granted to the queued period survives a
        // rollback. Submission or cancellation consumes it exactly once.
        self.deferred = None;
        self.cooldown = Some(now + Duration::from_secs(30));
    }
}

impl Peer {
    pub(in crate::session::wifi) fn tracking_stereo_input(&self) -> bool {
        self.stereo.comparison.is_some()
    }

    pub(in crate::session::wifi) fn compare_stereo(
        &mut self,
        now: Instant,
        id: u8,
        clients: Option<&Clients>,
    ) {
        let Some(clients) = clients else {
            self.stereo.comparison = None;
            self.stereo.rate_input = None;
            return;
        };
        if self.stereo.preset {
            if let Some((&other, c)) = clients.0.iter().find(|(slot, _)| **slot != id) {
                self.stereo
                    .rate_input
                    .get_or_insert_with(|| Box::new(RateInput::new(other, c, now)))
                    .update(other, c, now);
            }
            return;
        }
        let audio = self.audio.get();
        let fresh = self.stereo.recent(now, 3);
        self.stereo
            .comparison
            .get_or_insert_with(|| Box::new(Comparison::new(now, clients, audio)))
            .update(id, now, clients, audio, fresh);
    }
}
