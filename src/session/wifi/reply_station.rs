// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! On some radios an AP entry makes empty replies fast, but its power-save
//! queue can hold GIP data indefinitely. Keep the port closed and use
//! the entry only for empty replies. Commands stay in the ordinary
//! userspace queue until the kernel confirms removal.
use super::{
    Air, ControllerDelivery, Mac, Peer, RadioPolicy, Session, Wifi, hardware::TxCapabilities,
    stations,
};
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

type Request = (Mac, Option<u16>);
pub(super) type Worker = super::super::worker::Worker<Request, io::Result<()>, Request>;
pub(super) const STREAM_HOLDOFF: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(super) struct Station {
    pub(super) supported: bool,
    worker: Option<Worker>,
    owned: BTreeMap<Mac, u16>,
    refused: Option<Mac>,
    last_added: u8,
    disabled: bool,
    uncertain: bool,
}

impl Station {
    pub(super) fn new(policy: RadioPolicy, tx: TxCapabilities) -> Self {
        Self {
            // Driver queues and mandatory pairing entries already have
            // an owner. Only host-managed peers can use this path.
            supported: policy.wake_recovery
                && policy.delivery == ControllerDelivery::HostManaged
                && !policy.prepare_first_pairing
                && tx.can_use_uapsd(),
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(super) fn settle(&mut self) -> io::Result<()> {
        self.finish(true)
    }

    fn pending(&self) -> Option<Request> {
        self.worker.as_ref()?.pending
    }

    pub(super) fn idle(&self) -> bool {
        self.owned.is_empty() && self.pending().is_none()
    }

    // Share one AID namespace with pairing, driver delivery and power-off.
    // A pending ADD reserves its ID. A pending DEL still owns the old ID.
    pub(super) fn reserves(&self, aid: u16) -> bool {
        self.pending().is_some_and(|(_, id)| id == Some(aid))
            || self.owned.values().any(|&id| id == aid)
    }

    pub(super) fn blocks(&self, mac: Mac) -> bool {
        self.owned.contains_key(&mac) || self.pending().is_some_and(|(m, _)| m == mac)
    }

    fn finish(&mut self, wait: bool) -> io::Result<()> {
        if self.uncertain {
            return Err(io::Error::other("unknown Wi-Fi reply station state"));
        }
        let Some(worker) = self.worker.as_mut() else {
            return Ok(());
        };
        let Some(((mac, aid), result)) = worker.result(wait)? else {
            return Ok(());
        };
        // A lost netlink result must abort the AP, including direct
        // output on shutdown. Only a definite refusal permits fallback.
        self.uncertain = true;
        match (aid, result) {
            (Some(id), Ok(())) => {
                self.owned.insert(mac, id);
            }
            (None, result) => {
                if let Err(e) = result
                    && e.kind() != io::ErrorKind::NotFound
                {
                    return Err(e);
                }
                self.owned.remove(&mac);
            }
            // Capacity or a foreign entry can affect one controller only.
            (Some(_), Err(e)) => {
                stations::refused(e)?;
                self.refused = Some(mac);
            }
        }
        self.uncertain = false;
        Ok(())
    }

    fn request(&mut self, io: &impl Air, mac: Mac, aid: Option<u16>) -> io::Result<()> {
        if self.worker.is_none() {
            match io.reply_worker() {
                Ok(w) => self.worker = Some(w),
                Err(e) => {
                    eprintln!("Could not start Wi-Fi reply worker ({e}). Keeping host timing.");
                    self.disabled = true;
                    return Ok(());
                }
            }
        }
        self.worker.as_mut().unwrap().submit((mac, aid), (mac, aid))
    }

    // Called on teardown, never for an ordinary command or input.
    pub(super) fn close(&mut self, io: &impl Air) -> io::Result<()> {
        self.finish(true)?;
        while let Some(&mac) = self.owned.keys().next() {
            self.request(io, mac, None)?;
            self.finish(true)?;
        }
        self.refused = None;
        Ok(())
    }
}

// One kernel entry covers the whole controller. An output stream
// cannot wait for DEL_STATION, even between two render deadlines.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Access {
    #[default]
    Alone,
    Input,
    Busy,
    Playback,
}

impl super::super::Client {
    pub(super) fn reply_access(&self) -> Access {
        let mut access = Access::Alone;
        for ep in self.endpoints.range(1..).map(|(_, ep)| ep) {
            // The protection bit describes the most recent packet, not
            // whether the accessory is still present after an unplug.
            if ep.detached {
                continue;
            }
            if !ep.protected
                || ep.identity.is_none()
                || ep.request.is_some()
                || ep.held.is_some()
                || ep.config.is_some()
                || ep.start_request.is_some()
            {
                return Access::Busy;
            }
            if let Some(audio) = &ep.audio {
                if !audio.allows_direct_replies() {
                    return if audio.render_deadline().is_some() {
                        Access::Playback
                    } else {
                        Access::Busy
                    };
                }
            } else if !(ep.is_chatpad && self.chatpad == Some(true) && ep.hid.is_some()) {
                // Includes unknown endpoints and failed or revoked bindings.
                return Access::Busy;
            }
            access = Access::Input;
        }
        access
    }
}

// After a gap during another player's stream, retry a previously
// confirmed route once, on fresh input after playback ends.
#[derive(Default)]
enum PlaybackRetry {
    #[default]
    Available,
    AwaitingInput(u64),
    // The unconfirmed route went silent while a different pad joined.
    // Require fresh authenticated input and an established stream.
    JoinGap(u64),
    Used,
}

#[derive(Default)]
pub(super) struct Route {
    access: Access,
    resume: bool,
    rejoin: bool,
    playback_retry: PlaybackRetry,
    last_primary_wake: Option<Instant>,
    pub enabled: bool,
    pub blocked: bool,
    pub installed: bool,
    pub failed: bool,
    pub retry_late: bool,
    pub confirmed: bool,
    last_report: Option<Instant>,
    quick: u16,
    stalled: u8,
    setup_since: Option<Instant>,
    last_stream: Option<Instant>,
    quiet_until: Option<Instant>,
    after_ack: Option<(Instant, Duration)>,
    render_busy: bool,
    pub shared_stereo: bool,
    stereo_busy: bool,
    yielded: bool,
}

impl Route {
    pub fn clear_accessory_hint(&mut self) {
        self.resume = false;
        self.last_primary_wake = None;
        if matches!(
            self.playback_retry,
            PlaybackRetry::AwaitingInput(_) | PlaybackRetry::JoinGap(_)
        ) {
            self.playback_retry = PlaybackRetry::Used;
            self.failed = true;
        }
    }

    pub fn input_accessory(&self) -> bool {
        self.access == Access::Input
    }

    pub fn rejoined_after_gap(&mut self) {
        self.rejoin = true;
    }

    // An interleaved key or microphone packet is a real command window,
    // but the time between it and a stick report is not a pad period.
    pub fn primary_gap(&mut self, now: Instant, gap: Duration, data: &[u8]) -> Option<Duration> {
        match self.access {
            Access::Busy | Access::Playback => return None,
            Access::Alone => return Some(gap),
            Access::Input => (),
        }
        if !data.is_empty() && super::peer::primary_sequence(data).is_none() {
            return None;
        }
        self.last_primary_wake
            .replace(now)
            .map(|last| now.saturating_duration_since(last))
    }

    pub fn select(&mut self, enable: bool) {
        self.enabled = enable;
        self.last_report = None;
        self.quick = 0;
        self.stalled = 0;
        self.confirmed = false;
        self.after_ack = None;
        self.setup_since = None;
    }

    // This runs only after the session has delivered a fresh primary
    // report. Empty TX_NOACK submissions have no useful status of their
    // own. A rest, a duplicate or a delayed keepalive proves nothing.
    pub fn report(
        &mut self,
        id: u8,
        now: Instant,
        previous_wake: Instant,
        queued: bool,
        cycle: Option<Duration>,
    ) {
        let Some(period) = cycle else { return };
        let Some(last) = self.last_report.replace(now) else {
            return;
        };
        let gap = now.saturating_duration_since(last);
        if gap >= period / 2 && gap <= period * 5 / 2 {
            if self.installed {
                self.quick = self.quick.saturating_add(1);
                if !self.confirmed && self.quick >= 64 {
                    self.confirmed = true;
                    session_info!("Slot {id} · Adaptive timing · confirmed direct empty replies");
                }
            }
            self.stalled = 0;
        } else {
            self.quick = 0;
            let backlogged = queued
                && previous_wake == last
                && self.installed
                && (period * 5..=period * 36).contains(&gap);
            self.stalled = if backlogged {
                self.stalled.saturating_add(1)
            } else {
                0
            };
            if self.stalled >= 2 {
                self.failed = true;
            }
        }
    }

    // A keepalive ACK is real data. Without the direct entry, following
    // it with slow optional replies can crowd out another pad's uplink.
    // Skip at most two regular wakes during that handoff. Each must be
    // at least 3/4 of a cycle apart and within 2 1/8 cycles of the ACK.
    pub fn keepalive_sent(&mut self, now: Instant, cycle: Duration) {
        self.after_ack = Some((now + cycle * 2 + cycle / 8, cycle));
    }

    pub fn yield_fast_reply(&mut self, now: Instant, gap: Duration) -> bool {
        let Some((until, cycle)) = self.after_ack else {
            return false;
        };
        if !self.installed && now <= until && (cycle * 3 / 4..=cycle * 5 / 4).contains(&gap) {
            return true;
        }
        self.after_ack = None;
        false
    }

    // Measure idle spacing from the last successful reply. Using the
    // previous poll instead can starve a pad that keeps polling at 8 ms.
    // Never yield two consecutive input replies. During sustained stereo
    // pressure we can also spare a reply just after a successful write.
    pub fn yield_during_playback(
        &mut self,
        now: Instant,
        gap: Duration,
        idle: bool,
        last_empty: Option<Instant>,
    ) -> bool {
        if idle {
            return self.shared_stereo
                && last_empty.is_some_and(|at| {
                    let gap = if self.stereo_busy { 52 } else { 28 };
                    now.saturating_duration_since(at) < Duration::from_millis(gap)
                });
        }
        let recent = self.stereo_busy
            && last_empty
                .is_some_and(|at| now.saturating_duration_since(at) < crate::audio::INTERVAL * 2);
        self.yielded = (recent || self.render_busy && self.confirmed)
            && self.installed
            && !self.yielded
            && (Duration::from_millis(6)..=Duration::from_millis(10)).contains(&gap);
        self.yielded
    }

    pub fn submitted(&mut self, now: Instant, cycle: Option<Duration>, stream: bool) {
        self.after_ack = None;
        // Leave room for a data submission and its retries. Closely spaced
        // keepalive ACKs are common at slow wakes and must never extend
        // this to the sustained rumble/audio holdoff.
        let burst = stream
            && self.last_stream.replace(now).is_some_and(|last| {
                now.saturating_duration_since(last) < Duration::from_millis(160)
            });
        let guard = if burst {
            STREAM_HOLDOFF
        } else {
            cycle.map_or(Duration::from_millis(20), |p| p * 2)
        };
        self.quiet_until = Some(
            self.quiet_until
                .map_or(now + guard, |due| due.max(now + guard)),
        );
    }

    fn silence_limit(setup: bool, playback: bool) -> Duration {
        // A connected idle pad can miss several 65 ms polls during a
        // stream, including before the first movement after reconnect.
        // Keep setup and the two-second disconnect deadline unchanged.
        if !setup && playback {
            Duration::from_millis(500)
        } else {
            Duration::from_millis(250)
        }
    }

    fn check(
        &mut self,
        now: Instant,
        last_seen: Instant,
        setup: bool,
        playback: bool,
        joining: bool,
        reports: u64,
    ) {
        // Fail back well before encryption or link timeouts. A card
        // accepting NEW_STATION does not prove that it passes Xbox polls.
        let limit = Self::silence_limit(setup, playback);
        let rejoin = std::mem::take(&mut self.rejoin);
        if self.enabled && self.installed {
            if rejoin || now.saturating_duration_since(last_seen) >= limit {
                if !self.failed
                    && !setup
                    && self.confirmed
                    && playback
                    && matches!(self.playback_retry, PlaybackRetry::Available)
                {
                    self.playback_retry = PlaybackRetry::AwaitingInput(reports);
                } else if joining
                    && !rejoin
                    && !self.failed
                    && !setup
                    && !playback
                    && !self.confirmed
                    && self.access == Access::Alone
                    && matches!(self.playback_retry, PlaybackRetry::Available)
                {
                    self.playback_retry = PlaybackRetry::JoinGap(reports);
                } else {
                    self.failed = true;
                }
            }
            if setup {
                self.failed |=
                    now.saturating_duration_since(*self.setup_since.get_or_insert(now)) >= limit;
            }
        }
        if !setup || !self.enabled {
            self.setup_since = None;
        }
        if let PlaybackRetry::AwaitingInput(count) = self.playback_retry {
            if playback {
                // A stick report while the radio is still carrying the
                // competing stream is not evidence that the load ended.
                self.playback_retry = PlaybackRetry::AwaitingInput(reports);
            } else if reports > count {
                self.playback_retry = PlaybackRetry::Used;
            }
        }
    }
}

impl Peer {
    pub(super) fn direct_profile(&self) -> Option<crate::status::TimingProfile> {
        if !self.route.enabled || !self.route.confirmed || self.route.failed {
            return None;
        }
        Some(crate::status::TimingProfile {
            context: self.timing_context?,
            replies: crate::status::Timings::default(),
            direct_report_us: Some(self.recovery.cycle()?.as_micros() as u32),
        })
    }
}

impl<T: Air> Wifi<T> {
    pub(super) fn close_reply_station(&mut self) -> io::Result<()> {
        if !self.stations.replies.supported {
            return Ok(());
        }
        self.stations.replies.close(&self.io)?;
        for (&id, peer) in &mut self.peers {
            if peer.route.enabled {
                peer.select_route(id, Instant::now(), false);
            }
            peer.route = Route::default();
        }
        Ok(())
    }
}

impl Peer {
    // The primary endpoint's accepted layout determines eligibility.
    // Confirmation still requires fresh, authenticated gamepad reports.
    fn reply_candidate(&self, client: &super::super::Client) -> bool {
        !self.skip_empty
            && !self.route.failed
            && !self.noack_refused.get()
            && self.delivery == ControllerDelivery::HostManaged
            && client.mac == self.mac
            && client.retirement().is_none()
            && client.primary_gamepad()
            && (client.gamepad_ready()
                || matches!(client.link, super::super::Link::KeyInstalled { .. }))
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    pub(super) fn update_reply_station(
        &mut self,
        now: Instant,
        mut timeout: Duration,
    ) -> io::Result<Duration> {
        self.r.stations.replies.finish(false)?;
        let refused = self.r.stations.replies.refused.take();
        let eligible = self.r.stations.replies.supported
            && !self.r.stations.replies.disabled
            && self.can_recover_replies();
        let mut wanted = [None; super::super::MAX_SLOTS as usize];
        let mut add = None;
        let last = self.r.stations.replies.last_added;
        // Playback and an installed direct entry are mutually exclusive
        // on one peer. A stream here belongs to a different player.
        let playback = self
            .r
            .peers
            .values()
            .any(|p| p.route.access == Access::Playback);
        let joining = self.r.peers.values().any(|p| p.setup);
        let competing = playback && eligible && self.r.peers.len() > 1;
        let shared_stereo = competing
            && self.clients.0.iter().any(|(id, c)| {
                self.r.peers.get(id).is_some_and(|p| {
                    p.delivery == ControllerDelivery::HostManaged
                        && (self.r.io.fast_playback() || p.assisting_stereo(now))
                }) && c.endpoints.values().any(|ep| {
                    ep.audio
                        .as_ref()
                        .is_some_and(crate::audio::Audio::stereo_playback)
                })
            });
        // Setup retries can switch to single-attempt nulls before this
        // controller has enough TX samples to qualify. On the affected
        // MT7922, try the fast path for the other saved gamepads as well.
        // All the normal station, command and fallback checks still apply.
        let stereo_preset = shared_stereo
            && self.r.io.fast_playback()
            && self.r.io.policy().series_wake_replies
            && self.r.wake_timing == super::recovery::Mode::Automatic;
        // One headset and one active original Xbox One on the same radio.
        // Keep the second transmit slot free for the pad's uplink. Recheck
        // both roles on every pass. A motor command temporarily removes
        // the station while the same player's input is still arriving.
        let other_input = stereo_preset
            && !joining
            && self.r.peers.len() == 2
            && self.r.peers.iter().any(|(id, p)| {
                p.route.access == Access::Alone
                    && (p.route.installed || p.motor_handoff(now).is_some())
                    && !p.route.failed
                    && self.xbox_one_recovery(p.mac)
                    && self
                        .clients
                        .0
                        .get(id)
                        .is_some_and(super::super::Client::input_ready)
            });
        let stereo_busy = shared_stereo
            && !joining
            && self
                .r
                .peers
                .values()
                .any(|p| p.route.access == Access::Playback && p.stereo_busy(now));
        let render_busy = competing
            && self
                .r
                .peers
                .values()
                .any(|p| p.route.access == Access::Playback && p.crowded_render(now));
        let mut protect = None;
        for (&id, p) in &mut self.r.peers {
            p.setup_contention = competing && joining && !p.setup;
            p.share_with_gamepad(other_input && p.route.access == Access::Playback);
            p.route.render_busy = render_busy && !joining && p.route.access == Access::Alone;
            p.route.shared_stereo = shared_stereo && p.route.access == Access::Alone;
            p.route.stereo_busy = stereo_busy && p.route.shared_stereo;
            p.route.failed |= refused == Some(p.mac);
            let client = self.clients.0.get(&id);
            // Check on each wake, not just at the 100 ms maintenance tick.
            // Normal Series idle polls are ~65 ms apart. Leave room before
            // the direct entry times out, or during a live, saved controller's
            // Identify and retried fragment ACKs, before protected setup.
            if competing
                && !shared_stereo
                && let Some(c) = client
                && p.delivery == ControllerDelivery::HostManaged
            {
                let gap = now.saturating_duration_since(p.last_seen);
                if p.setup
                    && p.key.is_none()
                    && gap < crate::audio::INTERVAL * 2
                    && c.endpoints
                        .get(&0)
                        .is_some_and(|ep| ep.request.is_some() || ep.authentication_retrying(now))
                    && self.bonds.paired().contains_key(&p.mac)
                {
                    protect = Some((id, true));
                } else if (Duration::from_millis(130)..Duration::from_millis(250)).contains(&gap)
                    && c.gamepad_ready()
                {
                    protect.get_or_insert((id, false));
                }
            }
            let reports = client.map_or(0, |c| c.rx_stats.report_count());
            p.route.check(
                now,
                p.last_seen,
                p.setup,
                playback,
                joining && self.r.io.policy().series_wake_replies,
                reports,
            );
            let access = client.map_or(Access::Busy, super::super::Client::reply_access);
            if let PlaybackRetry::JoinGap(before) = p.route.playback_retry
                && stereo_preset
                && !joining
                && access == Access::Alone
                && reports > before
            {
                p.route.playback_retry = PlaybackRetry::Used;
            }
            let candidate = eligible
                && !self.r.stations.owned.contains_key(&p.mac)
                && !self.r.stations.power_offs.contains_key(&p.mac)
                && self.bonds.paired().contains_key(&p.mac)
                && client.is_some_and(|client| p.reply_candidate(client));
            let qualified = candidate
                && (p.route.enabled
                    || p.route.resume
                    || p.route.retry_late
                    || p.series_default
                    || (stereo_preset && access == Access::Alone)
                    || p.recovery.late_replies());
            // A new accessory must finish protected discovery before
            // borrowing the command path. Keep only this association's
            // qualification during the pause, never a confirmed result.
            // A headset unplug releases this pad's command path. Don't
            // start another station change while a different pad is
            // still associating. Existing stations stay independent.
            let hold_resume = joining && !p.setup && !p.route.enabled && p.route.resume;
            let available = !hold_resume
                && !matches!(
                    p.route.playback_retry,
                    PlaybackRetry::AwaitingInput(_) | PlaybackRetry::JoinGap(_)
                )
                && match access {
                    Access::Alone => true,
                    Access::Input => client.is_some_and(super::super::Client::input_ready),
                    Access::Busy | Access::Playback => false,
                };
            let changed = access != p.route.access;
            if changed {
                p.route.last_primary_wake = None;
                if p.learning && access != Access::Alone {
                    p.stop_recovery(id, now);
                }
                if access == Access::Playback && candidate {
                    session_info!(
                        "Slot {id} · Adaptive timing · headset playback reserves command delivery"
                    );
                }
                p.route.access = access;
            }
            p.route.resume = qualified && !available;
            let enable = qualified && available;
            if enable != p.route.enabled || (enable && changed) {
                p.select_route(id, now, enable);
            }
            if enable
                && p.pending.get_mut().is_empty()
                && now.saturating_duration_since(p.last_seen)
                    < Route::silence_limit(p.setup, playback)
            {
                if let Some(due) = p.route.quiet_until.filter(|&due| now < due) {
                    timeout = timeout.min((due - now).max(Duration::from_millis(1)));
                } else {
                    wanted[usize::from(id - 1)] = Some(p.mac);
                    if !self.r.stations.replies.blocks(p.mac)
                        && add.is_none_or(|(prev, _)| prev <= last && id > last)
                    {
                        add = Some((id, p.mac));
                    }
                }
            }
        }
        if let Some((id, discovery)) = protect {
            for (&other, p) in &mut self.r.peers {
                if other != id && p.route.access == Access::Playback {
                    p.make_room(now, discovery);
                }
            }
        }
        // One background request at a time. Always release command paths
        // and vanished peers before adding entries in round-robin order.
        if self.r.stations.replies.pending().is_none() {
            let remove = self
                .r
                .stations
                .replies
                .owned
                .keys()
                .find(|&&mac| !wanted.contains(&Some(mac)))
                .copied();
            if let Some(mac) = remove {
                self.r.stations.replies.request(&self.r.io, mac, None)?;
            } else if let Some((id, mac)) = add {
                let aid = self.r.stations.next_aid()?;
                self.r
                    .stations
                    .replies
                    .request(&self.r.io, mac, Some(aid))?;
                self.r.stations.replies.last_added = id;
            }
        }
        let replies = &self.r.stations.replies;
        for peer in self.r.peers.values_mut() {
            peer.route.blocked = replies.blocks(peer.mac);
            peer.route.installed = replies.owned.contains_key(&peer.mac)
                && replies.pending().is_none_or(|(m, _)| m != peer.mac);
        }
        if replies.pending().is_some() {
            timeout = timeout.min(Duration::from_millis(1));
        }
        Ok(timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfirmed_route_only_yields_after_recent_success_during_stereo_pressure() {
        let mut route = Route {
            installed: true,
            shared_stereo: true,
            ..Default::default()
        };
        let sent = Instant::now();
        let fast = crate::audio::INTERVAL;
        let recent = sent + fast;
        assert!(!route.yield_during_playback(recent, fast, false, Some(sent)));
        route.stereo_busy = true;
        assert!(!route.yield_during_playback(recent, fast, false, None));
        assert!(!route.yield_during_playback(recent + fast, fast, false, Some(sent)));
        assert!(!route.yield_during_playback(recent, fast * 2, false, Some(sent)));
        assert!(route.yield_during_playback(recent, fast, false, Some(sent)));
        assert!(!route.yield_during_playback(
            recent + fast * 3 / 4,
            fast * 3 / 4,
            false,
            Some(sent)
        ));
        route.installed = false;
        assert!(!route.yield_during_playback(recent, fast, false, Some(sent)));
    }
}
