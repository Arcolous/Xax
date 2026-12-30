// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Learn from existing playback. Only an empty computer radio can try a
//! different channel. The receiver and playback scheduler need no changes.
use super::{Air, Bonds, Mac, Mode, Plan, Session, Start, Wifi, Wireless, interface};
use crate::session::{ReconnectChannel, diagnostics::HEALTH_PERIOD, gamepads};
use serde::{Deserialize, Serialize};
use std::{
    io,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

mod history;
mod meter;
mod split;
pub(super) use history::{History, Store};
pub(super) use split::SplitWatch;

pub(super) fn outside_station_block(station: u8, xbox: u8) -> bool {
    xbox >= 36 && xbox != station && !history::same_80(station, xbox)
}

// Read independent playback history only as a hint. A split result
// depends on both channels and must never be written to that history.
pub(super) fn split_channel(
    plan: &Plan,
    bonds: &Bonds,
    native: Mac,
    channels: &[u8],
    scan: bool,
    cancelled: impl Fn() -> bool,
) -> Option<u8> {
    let wifi = plan.scan[0];
    // The first startup has no rating or prior attempts. A stable shared
    // link must still respect a refusal on a previous separate channel.
    let empty = super::passive::Trials::default();
    let trials = plan
        .history
        .as_ref()
        .and_then(|h| h.trials(wifi))
        .unwrap_or(&empty);
    let now = history::time();
    let shared_degraded_at = plan.history.as_ref().and_then(|h| h.degraded_at(wifi));
    if trials.cooling(now, shared_degraded_at) {
        return None;
    }
    let history = Store::open(plan, bonds, native)
        .and_then(|file| file.load().ok())
        .unwrap_or_default();
    // A scan can rule out more channels, but it cannot override a
    // refusal, recent playback failure or the station's own block.
    history.split_channel(wifi, channels, now, &interface::Nearby::default(), trials)?;
    let nearby = plan.split_observations(channels, scan, cancelled)?;
    history.split_channel(wifi, channels, now, &nearby, trials)
}

// Hundredths of a percentage point. The gap between the thresholds
// avoids chasing small changes on a working link.
const CLEAN: u16 = 50;
const POOR: u16 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Score {
    pub loss: u16,
    pub feedback: bool,
}

pub(super) struct Trial {
    first: u8,
    others: Vec<u8>,
    rotate_from: Option<u8>,
    retry_after: Option<u8>,
    block_search: bool,
    original: Vec<u8>,
}

impl Trial {
    pub(super) fn new(first: u8) -> Self {
        Self {
            first,
            others: Vec::new(),
            rotate_from: None,
            retry_after: None,
            block_search: false,
            original: Vec::new(),
        }
    }

    fn first_dwell(&self, saved: u8, remaining: &[u8]) -> ReconnectChannel {
        if self.block_search {
            return ReconnectChannel::AudioSearch(remaining.len());
        }
        // Recheck the accepted role's list. A different return channel
        // or a withdrawn alternative invalidates the shorter wait.
        if self.rotate_from == Some(saved)
            && self.retry_after.is_some_and(|ch| remaining.contains(&ch))
        {
            ReconnectChannel::AudioRetry
        } else {
            ReconnectChannel::AudioTrial
        }
    }
}

pub(super) struct Learning {
    mode: Mode,
    history: History,
    queued: History,
    meter: meter::Meter,
    last: Option<Instant>,
    dirty: bool,
    // Only a fresh measurement can arm one idle move. A failed candidate
    // cannot immediately send the empty radio round the channel list.
    armed: Option<u8>,
    idle_since: Option<Instant>,
    refreshed: bool,
    trial: Option<Trial>,
}

impl Learning {
    pub(super) fn new(mode: Mode) -> Self {
        Self {
            mode,
            history: History::default(),
            queued: History::default(),
            meter: meter::Meter::default(),
            last: None,
            dirty: false,
            armed: None,
            idle_since: None,
            refreshed: false,
            trial: None,
        }
    }

    pub(super) fn open(
        plan: &mut Plan,
        start: Start,
        bonds: &Bonds,
        native: Mac,
        reconnect: Option<ReconnectChannel>,
    ) -> (Option<Box<Self>>, Option<Store>) {
        if start != Start::Automatic
            || plan.wake.is_some()
            || !matches!(
                plan.mode,
                Mode::Independent | Mode::Dedicated(None) | Mode::Share
            )
        {
            return (None, None);
        }
        let mut learning = Box::new(Self::new(plan.mode));
        let store = Store::open(plan, bonds, native);
        if let Some(file) = &store {
            learning.history = file.load().unwrap_or_default();
            learning.queued = learning.history.clone();
        }
        if reconnect.is_some() && plan.scan.len() > 1 && plan.mode != Mode::Share {
            let previous = plan.scan[0];
            let now = history::time();
            if learning.history.needs_check(previous, now) {
                let nearby = interface::cached_channels(plan.parent);
                if let Some(trial) = learning.choose(previous, &plan.scan, now, &nearby, |_| true) {
                    learning.try_first(trial, &mut plan.scan);
                }
            }
        }
        (Some(learning), store)
    }

    fn choose(
        &self,
        current: u8,
        scan: &[u8],
        now: u64,
        nearby: &interface::Nearby,
        allowed: impl Fn(u8) -> bool,
    ) -> Option<Trial> {
        if !matches!(self.mode, Mode::Independent | Mode::Dedicated(None)) {
            return None;
        }
        // Retain the disconnected sharing policy and the selected role's
        // exact list. Do not send a 5 GHz headset to an untested slower band.
        let five =
            current >= 36 || (self.mode == Mode::Independent && scan.iter().any(|&ch| ch >= 36));
        self.history.choose(
            current,
            scan.iter()
                .copied()
                .filter(|&ch| ch != current && (!five || ch >= 36) && allowed(ch)),
            now,
            nearby,
        )
    }

    // The driver gets the previous preference as its single fallback
    // until it accepts the first trial beacon.
    pub(super) fn try_first(&mut self, mut trial: Trial, scan: &mut [u8]) {
        if trial.first == scan[0] {
            // An unconfirmed channel measured poorly. Its best alternative
            // is already the saved preference, so leave that in place.
            self.trial = None;
            return;
        }
        trial.original = scan.to_vec();
        trial.others.retain(|&ch| ch != scan[0]);
        let index = scan.iter().position(|&v| v == trial.first).unwrap();
        scan[..=index].rotate_right(1);
        self.trial = Some(trial);
    }

    pub(super) fn testing(&self, channel: u8) -> bool {
        self.trial
            .as_ref()
            .is_some_and(|t| t.first == channel || t.others.contains(&channel))
    }

    pub(super) fn left_first_dwell(&mut self, channel: u8) {
        if let Some(trial) = &mut self.trial
            && trial.first == channel
            && let Some(source) = trial.rotate_from.take()
        {
            self.history.unanswered(source, channel);
            self.dirty = self.history.needs_write(&self.queued);
        }
    }

    pub(super) fn activity(&mut self) {
        self.idle_since = None;
    }

    pub(super) fn handoff(&mut self, shared: bool) {
        self.mode = if shared {
            Mode::Share
        } else {
            Mode::Independent
        };
        self.armed = None;
        self.trial = None;
        self.activity();
        self.reset_sample();
    }

    fn reset_sample(&mut self) {
        if self.last.take().is_some() {
            self.meter = meter::Meter::default();
        }
    }

    fn observe(&mut self, channel: u8, score: Score, time: u64) {
        self.history.update(channel, score, time);
        self.dirty = self.history.needs_write(&self.queued);
        self.armed = self.history.needs_check(channel, time).then_some(channel);
        if self.testing(channel) && score.loss <= CLEAN {
            self.trial = None;
        }
    }
}

impl<T: Air> Wifi<T> {
    // Keep index zero for timeout, cancellation and manual pairing.
    // The normal cyclic scan starts at the ranked suffix, then wraps
    // to the previous preference. No extra timers or live retunes.
    pub(super) fn begin_audio_trial(&mut self) -> ReconnectChannel {
        let Some(learning) = &mut self.audio_channels else {
            return ReconnectChannel::Candidate;
        };
        let Some(trial) = &learning.trial else {
            return ReconnectChannel::Candidate;
        };
        // A driver retry can return a different role with its own list.
        // Discard the pending plan unless both leading channels survived.
        if self.selected != 0
            || trial.first != self.scan[0]
            || self.scan.get(1) != trial.original.first()
        {
            learning.trial = None;
            return ReconnectChannel::Candidate;
        }
        self.scan.rotate_left(1);
        self.selected = self.scan.len() - 1;
        for &ch in &trial.others {
            if let Some(i) = self.scan[..self.selected].iter().position(|&v| v == ch) {
                self.scan[i..].rotate_left(1);
                self.selected -= 1;
            }
        }
        trial.first_dwell(self.scan[0], &self.scan[self.selected + 1..])
    }

    pub(super) fn cancel_audio_trial(&mut self) {
        if let Some(trial) = self.audio_channels.as_mut().and_then(|a| a.trial.take())
            && self.selected == 0
            && trial.original.first() == self.scan.first()
        {
            // Restore normal pairing order, without reviving a refused
            // channel or introducing a channel from another driver role.
            self.scan.sort_by_key(|ch| {
                trial
                    .original
                    .iter()
                    .position(|v| v == ch)
                    .unwrap_or(usize::MAX)
            });
        }
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    // Called on the existing 100 ms maintenance tick, never from a render
    // deadline or TX completion. No scan, serialization or disk I/O here.
    pub(super) fn audio_maintenance(
        &mut self,
        guard: &interface::Guard,
        now: Instant,
    ) -> io::Result<()> {
        let channel = self.r.channel();
        let Some(learning) = &mut self.r.audio_channels else {
            return Ok(());
        };
        if self.read_only || self.r.split || self.r.stopping {
            learning.reset_sample();
            return Ok(());
        }
        if learning.dirty
            && let Ok(mut pending) = guard.audio.try_lock()
        {
            learning.queued.clone_from(&learning.history);
            *pending = Some(learning.queued.clone());
            learning.dirty = false;
        }
        let busy = self.pair.opened_at.is_some()
            || self.pair.candidate.is_some()
            || self.pair.retry_beacon.is_some()
            || self.pair.next_scan.is_some()
            || self.r.stations.installing()
            || !self.r.stations.power_offs.is_empty()
            || self.r.peers.values().any(|p| p.setup);
        if busy || !self.clients.0.is_empty() || !self.r.peers.is_empty() {
            learning.activity();
        }
        if busy {
            learning.reset_sample();
            return Ok(());
        }
        if self.clients.0.is_empty() {
            learning.reset_sample();
            return self.try_idle_audio_channel(guard, now);
        }
        if learning
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < HEALTH_PERIOD)
        {
            return Ok(());
        }
        let previous = learning.last.replace(now);
        let streams = self.clients.0.iter().filter_map(|(&id, c)| {
            let peer = self.r.peers.get(&id)?;
            // An authenticated controller may be playing sound with the
            // sticks at rest. Saving the reconnect hint still requires input.
            if !c.gamepad_ready()
                || c.mac != peer.mac
                || c.retirement().is_some()
                || !self.bonds.paired().contains_key(&peer.mac)
                || c.history.health.front().is_some_and(|(at, s)| {
                    previous.is_some_and(|t| *at > t)
                        && s.max_driver_delay_us.is_some_and(|us| us >= 10_000)
                })
            {
                return None;
            }
            Some((id, c.associated, peer.audio.get()))
        });
        if let Some(score) = learning.meter.sample(streams) {
            if self.r.shared {
                // The watcher verifies the station and network before saving
                // a baseline. Never write to the independent channel history.
                if let Ok(mut pending) = guard.shared_audio.try_lock() {
                    *pending = Some((channel, super::passive::Playback::new(score)));
                }
                if score.loss >= POOR
                    && let Some(passive) = &mut self.passive
                {
                    passive.degraded(now);
                }
            } else {
                learning.observe(channel, score, history::time());
            }
        }
        Ok(())
    }

    fn try_idle_audio_channel(&mut self, guard: &interface::Guard, now: Instant) -> io::Result<()> {
        let current = self.r.channel();
        let (Some(learning), Some(optimizer)) = (&mut self.r.audio_channels, &mut self.optimizer)
        else {
            return Ok(());
        };
        if learning.armed != Some(current)
            || self.r.shared
            || !self.r.peers.is_empty()
            || self.r.stations.hint.is_some()
            || self.bonds.paired().is_empty()
        {
            return Ok(());
        }
        let Some(since) = learning.idle_since else {
            learning.idle_since = Some(now);
            learning.refreshed = false;
            guard.check_nearby.store(true, Ordering::Relaxed);
            return Ok(());
        };
        // Leave the whole normal reconnect grace period to the old link.
        let elapsed = now.saturating_duration_since(since);
        if elapsed < gamepads::GRACE {
            // NetworkManager may still have been paused at disconnect.
            // Give the watcher a second chance to read its cache without
            // starting a scan or waiting for the result.
            if !learning.refreshed && elapsed + Duration::from_secs(5) >= gamepads::GRACE {
                learning.refreshed = true;
                guard.check_nearby.store(true, Ordering::Relaxed);
            }
            return Ok(());
        }
        learning.armed = None;
        let nearby = guard.nearby.try_lock().map(|v| *v).unwrap_or_default();
        let Some(trial) = learning.choose(
            current,
            &self.r.scan,
            history::time(),
            &nearby,
            |candidate| optimizer.available(candidate, now),
        ) else {
            return Ok(());
        };
        let ch = trial.first;
        learning.try_first(trial, &mut self.r.scan);
        self.r.selected = self.r.scan.iter().position(|&v| v == current).unwrap();
        self.r.retune(ch, false, true)?;
        if self.r.channel() == ch {
            let first = self.r.begin_audio_trial();
            optimizer.audio_change(current, ch, now);
            self.pair.reconnect_scan(Instant::now(), first);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
