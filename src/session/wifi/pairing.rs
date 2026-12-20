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
    #[cfg(test)]
    MonitorFirst,
    #[cfg(test)]
    Prepared,
}

impl Support {
    pub(super) fn select(mode: Mode, basic_rates: [bool; 2], station_tx: bool) -> [Self; 2] {
        basic_rates.map(|supported| match mode {
            Mode::Receiver { .. } => Self::Receiver,
            _ if !supported => Self::ApOnly,
            _ if station_tx => Self::Station,
            _ => Self::MonitorRetry,
        })
    }
}

pub(super) fn band(channel: u8) -> usize {
    usize::from(channel > 11)
}

#[derive(Default)]
pub(super) struct Delivery {
    pub(super) station: Option<Mac>,
    pub(super) sent: u8,
    pub(super) missed: u8,
    pub(super) acknowledged: bool,
    associated: bool,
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
}

impl Delivery {
    fn finished(&self) -> bool {
        self.acknowledged || self.associated
    }

    // Host processing time only. The kernel and firmware can delay both
    // the transmission and delivery of the status report.
    pub(super) fn elapsed_ms(&self, now: Instant) -> u128 {
        self.submitted
            .map_or(0, |at| now.saturating_duration_since(at).as_millis())
    }

    fn take_cookie(&mut self, cookie: u64, acked: bool) -> bool {
        let Some(i) = self.cookies.iter().position(|&id| id == Some(cookie)) else {
            return false;
        };
        self.cookies[i] = None;
        // A previous monitor miss might describe any submission up to
        // that point. A cookie for a later submission is unambiguous.
        acked || i >= usize::from(self.monitor_through)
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

    pub(super) fn submit_pairing(&mut self, peer: Mac) -> io::Result<bool> {
        if self.delivery.sent >= ATTEMPTS || self.delivery.finished() {
            return Ok(false);
        }
        #[cfg(test)]
        if self.delivery.sent == 0 && self.pairing_support() == Support::Prepared {
            self.delivery.station = Some(peer);
        }
        let monitor = match self.pairing_support() {
            Support::MonitorRetry | Support::Station => self.delivery.missed != 0,
            #[cfg(test)]
            Support::MonitorFirst => self.delivery.sent == 0,
            _ => false,
        };
        let mut deferred_refusal = None;
        let report_refusal =
            |e| eprintln!("Monitor pairing retry unavailable ({e}). Using AP replies.");
        if monitor && !self.delivery.monitor_tried {
            let frame = wire::frame(0x70, self.mac, peer, &wire::PAIR_RESPONSE);
            match self.io.retry_pairing(&frame) {
                Ok(()) => {
                    self.delivery.monitor_tried = true;
                    self.delivery.sent += 1;
                    if self.delivery.sent == 1 {
                        self.delivery.submitted = Some(Instant::now());
                    } else {
                        println!("Wi-Fi pairing retry submitted via monitor at requested 6 Mb/s.");
                    }
                    return Ok(true);
                }
                Err(e) if tx_rejected(&e) || e.kind() == io::ErrorKind::TimedOut => {
                    return Ok(false);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
                    ) =>
                {
                    // A monitor refusal says nothing about NEW_STATION on
                    // the AP. Still allow that path after two missed replies.
                    self.delivery.monitor_tried = true;
                    if self.pairing_support() != Support::Station {
                        self.pairing_support[band(self.channel())] = Support::ApOnly;
                    }
                    if self.io.generic_card() {
                        deferred_refusal = Some(e);
                    } else {
                        report_refusal(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let sent = self.submit(peer, 0x70, &wire::PAIR_RESPONSE);
        if let Some(e) = deferred_refusal {
            report_refusal(e);
        }
        if !matches!(sent, Ok(Some(_))) && self.delivery.sent == 0 {
            self.release_pairing_peer()?;
        }
        if let Some(cookie) = sent? {
            self.delivery.cookies[usize::from(self.delivery.sent)] = Some(cookie);
            self.delivery.sent += 1;
            if self.delivery.sent == 1 {
                self.delivery.submitted = Some(Instant::now());
            } else {
                println!("Wi-Fi pairing retry submitted via AP.");
            }
            return Ok(true);
        }
        Ok(false)
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    pub(super) fn pairing_request(
        &mut self,
        peer: Mac,
        sequence: u16,
        retry: bool,
        signal: Option<i8>,
        now: Instant,
        invited: bool,
    ) -> io::Result<()> {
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
            if self.r.pair(peer)? {
                let elapsed = self.r.delivery.elapsed_ms(now);
                println!(
                    "Repeated pairing request · sequence {sequence} · retry {retry} · {elapsed} ms after first submission"
                );
                self.r.delivery.last_request = Some((sequence, now));
                if self.r.delivery.sent == ATTEMPTS {
                    self.close_retry_beacon()?;
                }
            }
        } else if self.pair.accepts(now) {
            self.r.delivery = Delivery {
                station: self.r.delivery.station,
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
                .delivery
                .station
                .is_some_and(|address| address != peer)
            {
                self.r.release_pairing_peer()?;
            }
            #[cfg(test)]
            if let Some(start) = self.r.trial_start
                && let Some(tx) = self.r.delivery.submitted
            {
                let rx = now.saturating_duration_since(start).as_micros();
                let tx = tx.saturating_duration_since(start).as_micros();
                println!(
                    "Host read request at +{rx} µs · first submission at +{tx} µs on observer clock."
                );
            }
            let signal = signal.map(|v| format!(" · {v} dBm")).unwrap_or_default();
            let request = if retry { "retry" } else { "request" };
            let route = if self.r.delivery.station.is_some() {
                "AP with temporary station"
            } else if self.r.delivery.monitor_tried {
                "Monitor"
            } else {
                "AP"
            };
            let result = match self.r.delivery.submitted {
                Some(at) => format!(
                    "{route} submission took {} µs",
                    at.saturating_duration_since(now).as_micros()
                ),
                None => "submission unconfirmed".to_owned(),
            };
            println!(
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
        if self.r.delivery.finished() {
            return Ok(());
        }
        if let Some(cookie) = cookie
            && !self.r.delivery.take_cookie(cookie, acked)
        {
            return Ok(());
        }
        let elapsed = self.r.delivery.elapsed_ms(now);
        if acked {
            self.r.delivery.acknowledged = true;
            self.r.delivery.failed_at = None;
            self.close_retry_beacon()?;
            self.r.release_pairing_peer()?;
            println!(
                "Pairing ACK · {tx} · {elapsed} ms after first submission. Waiting for association."
            );
        } else if self.r.delivery.miss(tx.sequence, cookie.is_some(), now) {
            if self.r.delivery.sent == 1 {
                self.r.pair(peer)?;
            }
            println!("Pairing reply without ACK · {tx} · {elapsed} ms after first submission");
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
                    restart: false,
                });
                println!("Advertising a pairing retry for the selected controller.");
            }
            if self.r.delivery.failed_at.is_some() {
                self.r.release_pairing_peer()?;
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
            || self.r.delivery.station.is_some()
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
        if self.r.pairing_support() != Support::Station
            || self.r.peers.values().any(|p| p.mac == peer)
            || now.max(Instant::now()) >= window
        {
            return Ok(false);
        }
        if let Some(station) = self.r.delivery.station {
            return Ok(station == peer);
        }
        if let Err(e) = self.r.io.pairing_station(peer, true) {
            // An ambiguous netlink result must tear down our private AP.
            // Never claim or remove an entry that the kernel says existed.
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted | io::ErrorKind::InvalidData
            ) || e.raw_os_error() == Some(nix::libc::ENOBUFS)
            {
                return Err(e);
            }
            eprintln!("Temporary station unavailable ({e}). Keeping ordinary replies.");
            return Ok(false);
        }
        self.r.delivery.station = Some(peer);
        if Instant::now() >= window {
            self.r.release_pairing_peer()?;
            return Ok(false);
        }
        Ok(true)
    }

    fn prepare_pairing_retry(&mut self, peer: Mac, now: Instant) -> io::Result<()> {
        let Some(window) = self.r.delivery.window else {
            return Ok(());
        };
        if !self.prepare_station(peer, now, window)? {
            return Ok(());
        }
        if self.pair.retry_beacon.is_none() {
            self.r.io.beacon(true)?;
        }
        self.pair.retry_beacon = Some(RetryBeacon {
            until: window,
            restart: true,
        });
        let now = now.max(Instant::now());
        if let Some(seconds) = self.pair.restart_seconds(now) {
            println!("{}", status::restart_prompt(seconds));
            self.pair.report_restart(now);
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
        println!("Pairing association arrived {elapsed} ms after first submission.");
        if let Some(ms) = since_request
            && self.r.delivery.sent > 1
        {
            println!("Association arrived {ms} ms after the most recent answered request.");
        }
        if let Some(at) = failure {
            let delay = now.saturating_duration_since(at).as_millis();
            println!(
                "Association followed the last missing ACK by {delay} ms. The controller may have returned to a remembered receiver."
            );
        }
        Ok(())
    }

    pub(super) fn expire_pairing_delivery(&mut self, now: Instant) -> io::Result<()> {
        if self.pair.retry_beacon.is_some_and(|b| now >= b.until) {
            self.close_retry_beacon()?;
        }
        // The last submission closes the beacon even if its TX status
        // never arrives. The separate authentication deadline can be later.
        if self.r.delivery.station.is_some()
            && self.r.delivery.window.is_some_and(|until| now >= until)
        {
            self.r.release_pairing_peer()?;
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
