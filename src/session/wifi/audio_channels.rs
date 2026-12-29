// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Learn from existing playback. Only an empty computer radio can try a
//! different channel. The receiver and playback scheduler need no changes.
use super::{Air, Bonds, Mac, Mode, Plan, Session, Start, Wifi, Wireless, interface};
use crate::session::{ReconnectChannel, diagnostics::HEALTH_PERIOD, gamepads};
use serde::{Deserialize, Serialize};
use std::{io, sync::atomic::Ordering, time::Instant};

mod history;
mod meter;
pub(super) use history::{History, Store};

// Hundredths of a percentage point. The gap between the thresholds
// avoids chasing small changes on a working link.
const CLEAN: u16 = 50;
const POOR: u16 = 100;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Score {
    loss: u16,
    feedback: bool,
}

pub(super) struct Learning {
    mode: Mode,
    history: History,
    meter: meter::Meter,
    last: Option<Instant>,
    dirty: bool,
    // Only a fresh measurement can arm one idle move. A failed candidate
    // cannot immediately send the empty radio round the channel list.
    armed: Option<u8>,
    idle_since: Option<Instant>,
    trial: Option<u8>,
}

impl Learning {
    pub(super) fn new(mode: Mode) -> Self {
        Self {
            mode,
            history: History::default(),
            meter: meter::Meter::default(),
            last: None,
            dirty: false,
            armed: None,
            idle_since: None,
            trial: None,
        }
    }

    pub(super) fn open(
        plan: &mut Plan,
        start: Start,
        bonds: &Bonds,
        native: Mac,
        reconnect: &mut Option<ReconnectChannel>,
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
        }
        if reconnect.is_some() && plan.scan.len() > 1 {
            let previous = plan.scan[0];
            let now = history::time();
            if learning
                .history
                .score(previous, now)
                .is_some_and(|s| s.loss > CLEAN)
            {
                let nearby = interface::cached_channels(plan.parent);
                if let Some(ch) = learning.choose(previous, &plan.scan, now, &nearby, |_| true) {
                    learning.try_first(ch, &mut plan.scan);
                    *reconnect = Some(ReconnectChannel::Candidate);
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
        nearby: &[u16; interface::CHANNELS.len()],
        allowed: impl Fn(u8) -> bool,
    ) -> Option<u8> {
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

    // Keep the old first choice immediately behind the candidate.
    fn try_first(&mut self, ch: u8, scan: &mut [u8]) {
        let index = scan.iter().position(|&v| v == ch).unwrap();
        scan[..=index].rotate_right(1);
        self.trial = Some(ch);
    }

    pub(super) fn testing(&self, channel: u8) -> bool {
        self.trial == Some(channel)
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
        self.activity();
        self.reset_sample();
    }

    fn reset_sample(&mut self) {
        if self.last.take().is_some() {
            self.meter = meter::Meter::default();
        }
    }

    fn observe(&mut self, channel: u8, score: Score, time: u64) {
        self.dirty |= self.history.update(channel, score, time);
        self.armed = (score.loss > CLEAN).then_some(channel);
        if self.testing(channel) && score.loss <= CLEAN {
            self.trial = None;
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
            *pending = Some(learning.history.clone());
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
                // The router determines this channel. Only contribute to the
                // existing same-network preference for a future startup.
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
            guard.check_nearby.store(true, Ordering::Relaxed);
            return Ok(());
        };
        // Leave the whole normal reconnect grace period to the old link.
        if now.saturating_duration_since(since) < gamepads::GRACE {
            return Ok(());
        }
        learning.armed = None;
        let nearby = guard.nearby.try_lock().map(|v| *v).unwrap_or_default();
        let Some(ch) = learning.choose(
            current,
            &self.r.scan,
            history::time(),
            &nearby,
            |candidate| optimizer.available(candidate, now),
        ) else {
            return Ok(());
        };
        learning.try_first(ch, &mut self.r.scan);
        self.r.selected = self.r.scan.iter().position(|&v| v == current).unwrap();
        self.r.retune(ch, false, true)?;
        if self.r.channel() == ch {
            optimizer.audio_change(current, ch, now);
            self.pair
                .reconnect_scan(Instant::now(), ReconnectChannel::Candidate);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
