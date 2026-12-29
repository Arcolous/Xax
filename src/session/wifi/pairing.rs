// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One invitation and at most three submitted replies. A radio can
//! acknowledge a frame before the controller starts association, and a
//! failure report can arrive more than once or after association.
use super::*;

const ATTEMPTS: u8 = 3;
// Successful controllers have taken almost three seconds to associate.
const ASSOCIATION_GRACE: Duration = Duration::from_secs(5);
// Give a scanning controller another pass without extending the user's
// original window, or letting another controller take its place.
const RETRY_BEACON: Duration = Duration::from_secs(6);

impl std::fmt::Display for frames::PairingTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sequence {}", self.sequence)?;
        if let Some(rate) = self.rate_500kbps {
            write!(f, " · reported {} Mb/s", f32::from(rate) / 2.0)?;
        }
        match (self.rate_500kbps, self.retries) {
            // mac80211 also emits zero when the driver supplies no
            // status rates from which to calculate the retry count.
            (None, Some(0)) => write!(f, " · reported retries 0 (no rate data)")?,
            (_, Some(count)) => write!(f, " · reported retries {count}")?,
            (_, None) => {}
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Support {
    Receiver,
    ApOnly,
    MonitorRetry,
    Station,
    MonitorFirst,
    #[cfg(test)]
    Prepared,
}

impl Support {
    pub(super) fn select(mode: Mode, tx: hardware::TxCapabilities) -> [Self; 2] {
        tx.basic_rates.map(|supported| match mode {
            Mode::Receiver { .. } => Self::Receiver,
            _ if !supported => Self::ApOnly,
            _ if tx.new_station => Self::Station,
            _ => Self::MonitorRetry,
        })
    }
}

pub(super) fn band(channel: u8) -> usize {
    usize::from(channel > 11)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ResyncTrigger {
    PollStall,
    FreshRequest,
    LinkLost,
}

#[derive(Default)]
pub(super) struct Delivery {
    pub(super) sent: u8,
    pub(super) missed: u8,
    pub(super) acknowledged: bool,
    associated: bool,
    resync: bool,
    failures: [u16; ATTEMPTS as usize],
    cookies: [Option<u64>; ATTEMPTS as usize],
    monitor_through: u8,
    awaiting_mirror: Option<u16>,
    failed_at: Option<Instant>,
    retry_until: Option<Instant>,
    window: Option<Instant>,
    last_request: Option<(u16, Instant)>,
    submitted: Option<Instant>,
    monitor_tried: bool,
    routes: [adaptive::Reply; ATTEMPTS as usize],
    pub(super) confirmed: Option<(Mac, u8, adaptive::Reply)>,
}

impl Delivery {
    fn finished(&self) -> bool {
        self.acknowledged || self.associated
    }

    fn missed_both(&self) -> bool {
        !self.acknowledged && self.sent == ATTEMPTS - 1 && self.missed == self.sent
    }

    pub(super) fn waiting_for_sync(&self, now: Instant) -> bool {
        self.resync && self.missed_both() && self.window.is_some_and(|until| now < until)
    }

    // Host processing time only. The kernel and firmware can delay both
    // the transmission and delivery of the status report.
    pub(super) fn elapsed_ms(&self, now: Instant) -> u128 {
        self.submitted
            .map_or(0, |at| now.saturating_duration_since(at).as_millis())
    }

    fn take_cookie(&mut self, cookie: u64, acked: bool) -> Option<adaptive::Reply> {
        let i = self.cookies.iter().position(|&id| id == Some(cookie))?;
        self.cookies[i] = None;
        // A previous monitor miss might describe any submission up to
        // that point. A cookie for a later submission is unambiguous.
        (acked || i >= usize::from(self.monitor_through)).then_some(self.routes[i])
    }

    fn miss(&mut self, sequence: u16, from_cookie: bool, now: Instant) -> bool {
        // In the opposite order the monitor has no cookie. Until it
        // mirrors the known failure, a different sequence can be the
        // same frame with a sequence number assigned by the driver.
        if !from_cookie && let Some(previous) = self.awaiting_mirror {
            if previous == sequence {
                self.awaiting_mirror = None;
            }
            return false;
        }
        // If the driver reuses sequence numbers, prefer incomplete
        // evidence to counting the same failure twice.
        let missed = usize::from(self.missed);
        if self.missed >= self.sent || self.failures[..missed].contains(&sequence) {
            return false;
        }
        self.failures[missed] = sequence;
        if from_cookie {
            self.awaiting_mirror = Some(sequence);
        } else {
            self.monitor_through = self.sent;
        }
        self.missed += 1;
        if self.missed == ATTEMPTS {
            self.failed_at = Some(now);
        }
        true
    }
}

impl<T: Air> Wifi<T> {
    // The AP can switch bands between invitations. A refused retry on
    // one band must not disable a supported rate on the other band.
    pub(super) fn pairing_support(&self) -> Support {
        self.pairing_support[band(self.channel())]
    }

    fn adaptive_pairing(&self) -> bool {
        self.adaptive
            .as_ref()
            .is_some_and(|a| a.permissions.pairing)
    }

    pub(super) fn retry_missed(&self) -> bool {
        self.io.policy().retry_missed(self.adaptive_pairing())
    }

    fn preferred_reply(&self, peer: Mac) -> adaptive::Reply {
        self.adaptive
            .as_ref()
            .map_or(adaptive::Reply::Ap, |a| a.reply(peer, self.channel()))
    }

    fn via_monitor(&mut self, peer: Mac) -> io::Result<bool> {
        let frame = wire::frame(0x70, self.mac, peer, &wire::PAIR_RESPONSE);
        let result = self.io.retry_pairing(&frame);
        if let Err(e) = &result {
            diagnose::send_error(diagnose::Route::Monitor, 0x70, e);
        }
        mark(Evidence::Submitted {
            route: diagnose::Route::Monitor,
            accepted: result.is_ok(),
        });
        match result {
            Ok(()) => {
                self.delivery.monitor_tried = true;
                self.delivery.routes[usize::from(self.delivery.sent)] = adaptive::Reply::Monitor;
                self.delivery.sent += 1;
                if self.delivery.sent == 1 {
                    self.delivery.submitted = Some(Instant::now());
                } else {
                    session_info!("Wi-Fi pairing retry submitted via monitor at requested 6 Mb/s.");
                }
                Ok(true)
            }
            Err(e) if tx_rejected(&e) || e.kind() == io::ErrorKind::TimedOut => Ok(false),
            Err(e) => Err(e),
        }
    }

    pub(super) fn submit_pairing(&mut self, peer: Mac) -> io::Result<bool> {
        if self.delivery.sent >= ATTEMPTS || self.delivery.finished() {
            return Ok(false);
        }
        #[cfg(test)]
        if self.delivery.sent == 0 && self.pairing_support() == Support::Prepared {
            self.stations.hint = Some(peer);
        }
        let monitor = match self.pairing_support() {
            Support::MonitorRetry | Support::Station => {
                self.delivery.missed != 0
                    || (self.delivery.sent == 0
                        && self.preferred_reply(peer) == adaptive::Reply::Monitor)
            }
            Support::MonitorFirst => self.delivery.sent == 0,
            _ => false,
        };
        let mut deferred_refusal = None;
        let report_refusal =
            |e| eprintln!("Monitor pairing retry unavailable ({e}). Using AP replies.");
        let tried_monitor = monitor && !self.delivery.monitor_tried;
        if tried_monitor {
            match self.via_monitor(peer) {
                Ok(sent) => return Ok(sent),
                Err(e) if unsupported(&e) => {
                    // A monitor refusal says nothing about NEW_STATION on
                    // the AP. Still allow that path after two missed replies.
                    self.delivery.monitor_tried = true;
                    if self.pairing_support() != Support::Station {
                        self.pairing_support[band(self.channel())] = Support::ApOnly;
                    }
                    if self.io.policy().prioritize_input {
                        deferred_refusal = Some(e);
                    } else {
                        report_refusal(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let sent = self.submit(peer, 0x70, &wire::PAIR_RESPONSE);
        mark(Evidence::Submitted {
            route: if self.stations.hint == Some(peer) {
                diagnose::Route::TemporaryStation
            } else {
                diagnose::Route::Ap
            },
            accepted: matches!(sent, Ok(Some(_))),
        });
        if let Some(e) = deferred_refusal {
            report_refusal(e);
        }
        // An explicit refusal did not transmit anything. A busy socket,
        // missing cookie or timeout is never a reason to duplicate a reply.
        let other_players = self.adaptive_pairing() && !self.peers.is_empty();
        if self.adaptive_pairing()
            && !tried_monitor
            && matches!(
                self.pairing_support(),
                Support::MonitorRetry | Support::Station
            )
            && sent.as_ref().is_err_and(unsupported)
        {
            let result = self.via_monitor(peer);
            if !matches!(result, Ok(true)) && self.delivery.sent == 0 {
                self.stations.release_hint(&self.io)?;
            }
            if other_players && result.as_ref().is_err_and(unsupported) {
                // Both routes were definitely refused. Keep the original
                // invitation and other controllers alive for a fresh sync.
                return Ok(false);
            }
            return result;
        }
        if !matches!(sent, Ok(Some(_))) && self.delivery.sent == 0 {
            self.stations.release_hint(&self.io)?;
        }
        if other_players && sent.as_ref().is_err_and(unsupported) {
            return Ok(false);
        }
        if let Some(cookie) = sent? {
            let index = usize::from(self.delivery.sent);
            self.delivery.cookies[index] = Some(cookie);
            if self.stations.hint == Some(peer) {
                self.delivery.routes[index] = adaptive::Reply::Prepared;
            }
            self.delivery.sent += 1;
            if self.delivery.sent == 1 {
                self.delivery.submitted = Some(Instant::now());
            } else {
                session_info!("Wi-Fi pairing retry submitted via AP.");
            }
            return Ok(true);
        }
        Ok(false)
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    // A remembered receiver can get an ordinary association after two
    // missed replies. Give a late Hello a chance. Only a fresh sync or
    // sustained polling on a completely unused link can retire that slot.
    // If the link itself drops first, keep the final reply available too.
    pub(super) fn start_resync(
        &mut self,
        mac: Mac,
        received: Instant,
        trigger: ResyncTrigger,
    ) -> Option<u8> {
        let delivery = &self.r.delivery;
        let now = received.max(Instant::now());
        if !self.r.retry_missed()
            || !delivery.associated
            || delivery.resync
            || !delivery.missed_both()
            || delivery.window.is_none_or(|until| now >= until)
            || self.r.stopping
            || self.pair.candidate != Some(mac)
            || !self.bonds.invited(mac, now)
        {
            return None;
        }
        let slot = self.clients.existing_slot(mac)?;
        let peer = self.r.peers.get(&slot)?;
        let client = &self.clients.0[&slot];
        if peer.mac != mac
            || received < client.last_association
            || !matches!(client.link, crate::session::Link::Open { deadline } if now < deadline)
            || !client.endpoints.is_empty()
            || !peer.no_setup_data()
            || peer.shutdown_pending()
        {
            return None;
        }
        if trigger == ResyncTrigger::PollStall
            && (now.saturating_duration_since(peer.last_seen) >= Duration::from_secs(1)
                || !peer::poll_stall(
                    now.saturating_duration_since(client.last_association),
                    peer.polls,
                ))
        {
            return None;
        }
        // Keep the same candidate, original window, TX status history
        // and final reply. A new request must never renew permission.
        self.r.delivery.associated = false;
        self.r.delivery.resync = true;
        mark(Evidence::Resync {
            polls: peer.polls,
            trigger,
        });
        Some(slot)
    }

    pub(super) fn pairing_request(
        &mut self,
        peer: Mac,
        sequence: u16,
        retry: bool,
        signal: Option<i8>,
        now: Instant,
        invited: bool,
    ) -> io::Result<()> {
        let current = now.max(Instant::now());
        if self.r.retry_missed()
            && self.pair.candidate == Some(peer)
            && (self.r.adaptive_pairing() || self.r.delivery.missed_both())
            && self.r.delivery.window.is_none_or(|until| current >= until)
        {
            return Ok(());
        }
        // A fresh sync can arrive while the old link is still polling.
        // Submit first, before logging the disconnect or touching stations.
        let stale = if !invited && !retry {
            self.start_resync(peer, now, ResyncTrigger::FreshRequest)
        } else {
            None
        };
        let invited = invited || stale.is_some();
        if invited || self.pair.accepts(now) {
            mark(Evidence::Request { dbm: signal, retry });
        }
        if invited {
            let delivery = &self.r.delivery;
            // Reserve the last reply for the next request, not a burst
            // of link-layer retries from the same transmission.
            if delivery.sent == ATTEMPTS - 1
                && retry
                && delivery.last_request.is_some_and(|(previous, at)| {
                    previous == sequence
                        && now.saturating_duration_since(at) < Duration::from_millis(100)
                })
            {
                return Ok(());
            }
            let submitted = self.r.pair(peer)?;
            if let Some(slot) = stale {
                self.remove(slot, "fresh sync after missed pairing replies")?;
                if !submitted {
                    self.prepare_pairing_retry(peer, current)?;
                }
            }
            if submitted {
                let elapsed = self.r.delivery.elapsed_ms(now);
                session_info!(
                    "Repeated pairing request · sequence {sequence} · retry {retry} · {elapsed} ms after first submission"
                );
                self.r.delivery.last_request = Some((sequence, now));
                if self.r.delivery.sent == ATTEMPTS {
                    self.close_retry_beacon()?;
                }
            }
        } else if self.pair.accepts(now) {
            if self.r.diagnostic {
                diagnose::milestone(if self.bonds.paired().contains_key(&peer) {
                    diagnose::Milestone::PreviouslySaved
                } else {
                    diagnose::Milestone::NewToProfile
                });
            }
            // Some pads give no power-on hint. On the selected Intel card
            // try NEW_STATION once, before the first AP reply. A prior
            // power-on attempt or unconfirmed TX already used that chance.
            if (self.r.io.policy().prepare_first_pairing
                || (self.clients.0.is_empty()
                    && self.r.preferred_reply(peer) == adaptive::Reply::Prepared))
                && self.r.delivery.window != Some(self.pair.until)
                && self.r.stations.hint.is_none()
            {
                self.prepare_station(peer, now, self.pair.until)?;
            }
            self.r.delivery = Delivery {
                last_request: Some((sequence, now)),
                window: Some(self.pair.until),
                retry_until: (self.r.pairing_support() != Support::Receiver)
                    .then_some(self.pair.until.min(now + RETRY_BEACON)),
                ..Delivery::default()
            };
            // Submit before formatting or writing diagnostics. The pad
            // can already be leaving this channel.
            self.handle(Some(Event::Pair(peer)), now)?;
            // The first actual sync request wins. Don't delay that reply
            // waiting for the driver to remove an unrelated hint.
            if self
                .r
                .stations
                .hint
                .is_some_and(|address| address != peer || self.r.delivery.sent == 0)
            {
                self.r.stations.release_hint(&self.r.io)?;
            }
            #[cfg(test)]
            if let Some(start) = self.r.trial_start
                && let Some(tx) = self.r.delivery.submitted
            {
                let rx = now.saturating_duration_since(start).as_micros();
                let tx = tx.saturating_duration_since(start).as_micros();
                session_info!(
                    "Host read request at +{rx} µs · first submission at +{tx} µs on observer clock."
                );
            }
            let signal = signal.map(|v| format!(" · {v} dBm")).unwrap_or_default();
            let request = if retry { "retry" } else { "request" };
            let route = match self.r.delivery.routes[0] {
                adaptive::Reply::Prepared => "AP with temporary station",
                adaptive::Reply::Monitor => "Monitor",
                adaptive::Reply::Ap => "AP",
            };
            let result = match self.r.delivery.submitted {
                Some(at) => format!(
                    "{route} submission took {} µs",
                    at.saturating_duration_since(now).as_micros()
                ),
                None => "submission unconfirmed".to_owned(),
            };
            session_info!(
                "Controller pairing {request}{signal} · sequence {sequence} · channel {} · {result}",
                self.r.channel()
            );
        }
        Ok(())
    }

    pub(super) fn pairing_status(
        &mut self,
        peer: Mac,
        tx: frames::PairingTx,
        acked: bool,
        cookie: Option<u64>,
        now: Instant,
    ) -> io::Result<()> {
        // A late positive report during the provisional association
        // cancels recovery too. Do not count late negative duplicates.
        if self.r.delivery.finished()
            && !(acked && self.r.retry_missed() && self.r.delivery.missed_both())
        {
            return Ok(());
        }
        // A positive monitor report can be ambiguous after a retry.
        // An AP cookie identifies the corresponding submission exactly.
        let delivery = &mut self.r.delivery;
        let route = match cookie {
            Some(id) => match delivery.take_cookie(id, acked) {
                Some(route) => Some(route),
                None => return Ok(()),
            },
            None if delivery.sent == 1 => Some(delivery.routes[0]),
            None => None,
        };
        let elapsed = self.r.delivery.elapsed_ms(now);
        if acked {
            diagnose::status(ReplyKind::Pairing, true, cookie.is_some(), Some(tx));
            if self.r.adaptive_pairing() {
                // The invitation still has to finish and deliver input.
                // Cancellation or a new window must discard this evidence.
                self.r.delivery.confirmed = route.map(|r| (peer, self.r.channel(), r));
            }
            self.r.delivery.acknowledged = true;
            self.r.delivery.failed_at = None;
            self.close_retry_beacon()?;
            self.r.stations.release_hint(&self.r.io)?;
            session_info!("Pairing ACK · {tx} · {elapsed} ms after first submission.");
        } else if self.r.delivery.miss(tx.sequence, cookie.is_some(), now) {
            diagnose::status(ReplyKind::Pairing, false, cookie.is_some(), Some(tx));
            if self.r.delivery.sent == 1
                && !(self.r.adaptive_pairing()
                    && self
                        .r
                        .delivery
                        .window
                        .is_none_or(|until| now.max(Instant::now()) >= until))
            {
                self.r.pair(peer)?;
            }
            session_info!("Pairing reply without ACK · {tx} · {elapsed} ms after first submission");
            if self.r.delivery.sent < ATTEMPTS
                && self.pair.retry_beacon.is_none()
                && let Some(until) = self.r.delivery.retry_until
                && now.max(Instant::now()) < until
            {
                // This is only a discovery hint. Pairing::accepts stays
                // false and the original invitation and channel stay put.
                self.r.io.beacon(true)?;
                self.pair.retry_beacon = Some(RetryBeacon {
                    until,
                    action: None,
                });
                session_info!("Advertising a pairing retry for the selected controller.");
            }
            if self.r.delivery.failed_at.is_some() {
                self.r.stations.release_hint(&self.r.io)?;
                eprintln!(
                    "No ACK reported for any of the {ATTEMPTS} pairing replies. Waiting for a late association."
                );
            } else if self.r.delivery.missed == ATTEMPTS - 1 && self.r.delivery.sent < ATTEMPTS {
                self.prepare_pairing_retry(peer, now)?;
            }
        }
        Ok(())
    }

    // Some pads look for the previous receiver before the user presses
    // sync. Attempt one hint per open window, only on an idle card.
    // No invitation, scan extension, address persisted or access granted.
    pub(super) fn prepare_early_reply(&mut self, peer: Mac, now: Instant) -> io::Result<()> {
        if self.r.pairing_support() != Support::Station
            || !self.pair.accepts(now)
            || !self.clients.0.is_empty()
            || self.r.delivery.window == Some(self.pair.until)
            || self.r.stations.hint.is_some()
        {
            return Ok(());
        }
        self.r.delivery = Delivery {
            window: Some(self.pair.until),
            ..Delivery::default()
        };
        if self.prepare_station(peer, now, self.pair.until)? {
            self.pair.progress("Prepared a directed reply. Hold the controller's pairing button until it flashes rapidly.");
        }
        Ok(())
    }

    fn prepare_station(&mut self, peer: Mac, now: Instant, window: Instant) -> io::Result<bool> {
        // Let the previous reply stations drain before pairing,
        // including a controller that has already released its slot.
        if self.r.pairing_support() != Support::Station
            || !self.r.stations.replies.idle()
            || self.r.peers.values().any(|p| p.mac == peer)
            || now.max(Instant::now()) >= window
        {
            return Ok(false);
        }
        self.r.stations.prepare_hint(&self.r.io, peer, window)
    }

    pub(super) fn prepare_pairing_retry(&mut self, peer: Mac, now: Instant) -> io::Result<()> {
        let Some(window) = self.r.delivery.window else {
            return Ok(());
        };
        // A temporary station is optional for resync. Its refusal must
        // not leave the controller waiting without a beacon or a prompt.
        if !self.prepare_station(peer, now, window)? && !self.r.retry_missed() {
            return Ok(());
        }
        if now.max(Instant::now()) >= window {
            return Ok(());
        }
        if self.pair.retry_beacon.is_none() {
            self.r.io.beacon(true)?;
        }
        use status::RetryAction;
        let action = if self.r.delivery.resync {
            RetryAction::Resync
        } else {
            RetryAction::Restart
        };
        self.pair.retry_beacon = Some(RetryBeacon {
            until: window,
            action: Some(action),
        });
        let now = now.max(Instant::now());
        if let Some((action, seconds)) = self.pair.retry(now) {
            diagnose::milestone(match action {
                RetryAction::Restart => diagnose::Milestone::RestartRequested,
                RetryAction::Resync => diagnose::Milestone::ResyncRequested,
            });
            self.pair.progress(&action.prompt(seconds));
        }
        Ok(())
    }

    fn close_retry_beacon(&mut self) -> io::Result<()> {
        if self.pair.retry_beacon.take().is_some() {
            self.r.io.beacon(false)?;
        }
        Ok(())
    }

    pub(super) fn pairing_associated(&mut self, now: Instant) -> io::Result<()> {
        let delivery = &mut self.r.delivery;
        if delivery.associated {
            return Ok(());
        }
        delivery.associated = true;
        let elapsed = delivery.elapsed_ms(now);
        let failure = delivery.failed_at.take();
        let since_request = delivery
            .last_request
            .map(|(_, at)| now.saturating_duration_since(at).as_millis());
        self.close_retry_beacon()?;
        session_info!("Pairing association arrived {elapsed} ms after first submission.");
        if let Some(ms) = since_request
            && self.r.delivery.sent > 1
        {
            session_info!("Association arrived {ms} ms after the most recent answered request.");
        }
        if let Some(at) = failure {
            let delay = now.saturating_duration_since(at).as_millis();
            session_info!(
                "Association followed the last missing ACK by {delay} ms. The controller may have returned to a remembered receiver."
            );
        }
        Ok(())
    }

    pub(super) fn expire_pairing_delivery(&mut self, now: Instant) -> io::Result<()> {
        if let Some(mac) = self.pair.candidate
            && let Some(slot) = self.start_resync(mac, now, ResyncTrigger::PollStall)
        {
            self.r.disassociate(mac)?;
            self.remove(slot, "pairing replies missed before Hello")?;
            self.prepare_pairing_retry(mac, now)?;
        }
        if self.pair.retry_beacon.is_some_and(|b| now >= b.until) {
            self.close_retry_beacon()?;
        }
        // The last submission closes the beacon even if its TX status
        // never arrives. The separate authentication deadline can be later.
        if self.r.stations.hint.is_some()
            && self.r.delivery.window.is_some_and(|until| now >= until)
        {
            self.r.stations.release_hint(&self.r.io)?;
        }
        if self.r.delivery.resync
            && self.r.delivery.missed_both()
            && self.r.delivery.window.is_some_and(|until| now >= until)
            && let Some(mac) = self.pair.candidate
            && self.clients.existing_slot(mac).is_none()
        {
            // Do not leave the user waiting past the resync countdown.
            return self.end_pairing(status::PairingFeedback::TimedOut);
        }
        if let Some(at) = self.r.delivery.failed_at
            && now.saturating_duration_since(at) >= ASSOCIATION_GRACE
        {
            self.r.delivery.failed_at = None;
            if let Some(peer) = self.pair.candidate
                && self.clients.existing_slot(peer).is_none()
            {
                eprintln!(
                    "No association after the Wi-Fi pairing replies. Try another permitted channel."
                );
                self.end_pairing(status::PairingFeedback::Failed)?;
            }
        }
        Ok(())
    }
}
