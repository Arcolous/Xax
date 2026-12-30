// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One Linux Wi-Fi transport for an Xbox receiver or a user-selected radio.
//! The session still authorizes every association and authenticates
//! the controller before accepting protected GIP or creating Linux devices.
//!
//! The hardware module resolves device rules. The interface module plans
//! and owns Linux interfaces. The socket module handles packet I/O.
//! Stations tracks kernel AP entries independently of each peer's queue.
mod adaptive;
mod audio_channels;
mod calibration;
mod ccmp;
mod command;
pub(super) mod diagnose;
mod feedback;
mod frames;
mod hardware;
mod interface;
mod netlink;
mod nm;
mod pairing;
#[cfg(test)]
mod pairing_lab;
mod passive;
mod peer;
pub(super) mod polling;
mod profiles;
mod recovery;
mod reply_station;
mod roam;
mod run;
mod saved;
mod socket;
mod stations;
#[cfg(test)]
mod tests;
mod timing;
mod toggle;
mod voice;
mod wake;
mod watcher;

use super::{Bonds, Event, Mac, RetryBeacon, Session, Wireless, control_socket, wire};
#[cfg(test)]
use crate::gip::SYSTEM;
use crate::{power, radio::DiscoveryStatus, status, usb};
pub(crate) use command::{command, port};
use diagnose::{Confirmation, Evidence, ReplyKind, SetupRx, Step, mark, step};
use frames::{Incoming, Kind, Rejection, Reply};
use hardware::{ControllerDelivery, MonitorLayout, RadioPolicy};
pub(crate) use interface::receiver_wake;
use interface::{Mode, Plan};
use peer::{COMMAND_TID, EncryptionReply, Peer};
use run::run;
pub(crate) use run::{receiver, receiver_offline};
use std::{
    collections::BTreeMap,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
pub(crate) use toggle::{Preference, Settings, automatic_port, settings};

// Unlike a rejected channel or a connection change, a confirmed receive
// stall can persist after the Xbox interfaces are gone. Never restart into it.
#[derive(Debug)]
struct ReceptionStalled;

impl std::fmt::Display for ReceptionStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shared Wi-Fi stopped receiving. Xax stopped using the card. Check Wi-Fi connectivity before retrying")
    }
}

impl std::error::Error for ReceptionStalled {}

pub(crate) fn reception_stalled(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<ReceptionStalled>())
}

// An expected change of station state starts a new plan. It must never
// suppress the new connection as a failed attempt to share it.
#[derive(Debug)]
enum StationChanged {
    Changed,
    SharedFallback,
}

impl std::fmt::Display for StationChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "Wi-Fi connection changed. Rechecking the station",
            Self::SharedFallback => "Rechecking Wi-Fi for shared-channel fallback",
        })
    }
}

impl std::error::Error for StationChanged {}

fn station_changed() -> io::Error {
    io::Error::other(StationChanged::Changed)
}

fn shared_fallback(reason: impl std::fmt::Display) -> io::Error {
    eprintln!("Ending separate-channel trial: {reason}.");
    io::Error::other(StationChanged::SharedFallback)
}

fn is_shared_fallback(error: &io::Error) -> bool {
    matches!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<StationChanged>()),
        Some(StationChanged::SharedFallback)
    )
}

fn is_station_change(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<StationChanged>())
}

enum Role<'a> {
    Receiver(
        Option<usb::ReceiverControls>,
        Option<(&'a usb::Adapter, &'a std::fs::File)>,
    ),
    Supplement,
    Fixed,
}

#[derive(Clone, Copy, PartialEq)]
enum Start {
    Normal,
    Automatic,
    Pair,
    Saved,
    Triggers,
    TestWake,
}

impl Start {
    fn read_only(self) -> bool {
        matches!(self, Self::Saved | Self::TestWake)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PlaybackRate {
    #[default]
    Normal,
    Lower,
    Higher,
    Highest,
}

// Shared and Balanced require the same measured single-controller
// configuration. Only Balanced has changed the private voice queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaybackQueue {
    Standard,
    Shared,
    Balanced,
}

#[derive(Default)]
struct PlaybackSettings {
    rate: PlaybackRate,
    voice: Option<status::AudioDelivery>,
}

// The hardware boundary also permits deterministic controller tests with
// no network devices, permissions or radio transmissions.
trait Air {
    fn policy(&self) -> &RadioPolicy;
    fn fast_playback(&self) -> bool;
    fn adjustable_rate(&self) -> Option<PlaybackRate>;
    fn rejected(&self, reason: Rejection);
    fn beacon(&self, pairing: bool) -> io::Result<()>;
    fn tune(&self, channel: u8, pairing: bool, scan: &[u8]) -> io::Result<interface::Tuned>;
    fn retry_pairing(&self, frame: &[u8]) -> io::Result<()>;
    fn reply_worker(&self) -> io::Result<reply_station::Worker>;
    fn station_installer(&self) -> io::Result<stations::Installer>;
    fn station_with(
        &self,
        peer: Mac,
        aid: Option<u16>,
        delivery: ControllerDelivery,
    ) -> io::Result<()>;
    fn station(&self, peer: Mac, aid: Option<u16>) -> io::Result<()> {
        self.station_with(peer, aid, self.policy().delivery)
    }
    fn management(&self, frame: &[u8]) -> io::Result<u64>;
    fn transmit(&self, frame: &[u8], setup: bool, driver_rate: bool) -> io::Result<()>;
    fn transmit_playback(&self, frame: &[u8], driver_rate: bool, once: bool) -> io::Result<()>;
    fn transmit_null_once(
        &self,
        frame: &[u8; 26],
        setup: bool,
        driver_rate: bool,
    ) -> io::Result<()>;
}

// Only a definite rejection by the kernel permits a different delivery
// method or a local refusal. A missing ACK or a radio failure does not.
fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(nix::libc::EINVAL | nix::libc::EOPNOTSUPP)
    )
}

fn tx_rejected(error: &io::Error) -> bool {
    use nix::libc::{EBUSY, ENOBUFS};
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) || matches!(error.raw_os_error(), Some(EBUSY | ENOBUFS))
}

#[derive(Clone, Copy)]
struct SetupRetry {
    channel: u8,
    until: Instant,
    late: bool,
}

// Some original Xbox One pads need two reassociations following a
// single power-on. Carry the original deadline across both attempts.
#[derive(Clone, Copy)]
struct Rejoin {
    until: Instant,
    remaining: u8,
}

struct Wifi<T> {
    mac: Mac,
    scan: Vec<u8>,
    selected: usize,
    // Join the station worker before dropping the AP owner socket.
    stations: stations::Stations,
    io: T,
    indicator: Option<Arc<AtomicU8>>,
    peers: BTreeMap<u8, Peer>,
    pairing_support: [pairing::Support; 2],
    delivery: pairing::Delivery,
    adaptive: Option<adaptive::Adaptive>,
    #[cfg(test)]
    trial_peers: Option<Vec<Mac>>,
    #[cfg(test)]
    trial_start: Option<Instant>,
    // A guided diagnostic may admit only its original test controller.
    diagnostic: bool,
    calibrate: bool,
    wake_timing: recovery::Mode,
    profiles: Option<profiles::Profiles>,
    audio_channels: Option<Box<audio_channels::Learning>>,
    // One retry per saved peer on this radio after a failure to confirm
    // encryption. Never persisted or used for admission.
    setup_retry: BTreeMap<Mac, SetupRetry>,
    // A failed power-on can be followed by a reassociation instead of
    // a new association. Keep no slot, command, key or timing prediction.
    rejoins: BTreeMap<Mac, Rejoin>,
    // A saved pad can join and leave entirely between split startup checks.
    split_setup_departure: Option<Instant>,
    trial_play: calibration::Play,
    defer_elite_poll: bool,
    target: Option<Mac>,
    response_window: Option<u8>,
    stopping: bool,
    shared: bool,
    split: bool,
}

impl<T: Air> Wifi<T> {
    // Keep the return channel at index zero and the current channel
    // selected, including when the scan must wrap to reach the other band.
    fn prioritize_other_band(&mut self) {
        let current = self.channel();
        let different = |&ch: &u8| pairing::band(ch) != pairing::band(current);
        let next = self.selected + 1;
        if let Some(i) = self.scan[next..].iter().position(different) {
            self.scan[next..=next + i].rotate_right(1);
        } else if let Some(i) = self.scan[..self.selected].iter().position(different) {
            if i == 0 {
                self.scan[self.selected..].rotate_left(1);
                self.selected = self.scan.len() - 1;
            } else {
                self.scan[i..=self.selected].rotate_left(1);
                self.selected -= 1;
            }
        }
    }

    fn new(mac: Mac, scan: Vec<u8>, io: T) -> Self {
        Self {
            mac,
            scan,
            selected: 0,
            io,
            indicator: None,
            peers: BTreeMap::new(),
            stations: stations::Stations::default(),
            pairing_support: [pairing::Support::ApOnly; 2],
            delivery: pairing::Delivery::default(),
            adaptive: None,
            #[cfg(test)]
            trial_peers: None,
            #[cfg(test)]
            trial_start: None,
            diagnostic: false,
            calibrate: false,
            wake_timing: recovery::Mode::Automatic,
            profiles: None,
            audio_channels: None,
            setup_retry: BTreeMap::new(),
            rejoins: BTreeMap::new(),
            split_setup_departure: None,
            trial_play: calibration::Play::default(),
            defer_elite_poll: std::env::var("XAX_WIFI_DEFER_ELITE").as_deref() == Ok("1"),
            target: None,
            response_window: None,
            stopping: false,
            shared: false,
            split: false,
        }
    }

    fn retune(&mut self, channel: u8, pairing: bool, scanning: bool) -> io::Result<()> {
        if !self.peers.is_empty() || self.channel() == channel {
            return Ok(());
        }
        let Some(index) = self.scan.iter().position(|&ch| ch == channel) else {
            return Err(io::Error::other("unavailable Xbox channel"));
        };
        // Never carry a late station ACK or pairing hint across an AP stop.
        self.close_reply_station()?;
        self.stations.cancel_install(&self.io)?;
        self.stations.release_hint(&self.io)?;
        let retry = scanning && !self.shared && !self.diagnostic;
        let trial = retry
            && self
                .audio_channels
                .as_ref()
                .is_some_and(|a| a.testing(channel));
        // A driver refusal is different from an empty dwell. Keep the
        // single retry on the proven channel, even mid-rotation. Only
        // adopt a reduced scan if the driver actually rejected this one.
        let mut fallback;
        let scan = if trial && index != 0 {
            fallback = self.scan.clone();
            fallback[..=index].rotate_right(1);
            &fallback[..]
        } else if trial || (retry && self.adaptive.is_some()) {
            &self.scan[..]
        } else {
            &[]
        };
        let tuned = self.io.tune(channel, pairing, scan)?;
        self.stations.ap_stopped();
        self.rejoins.clear();
        if let Some(remaining) = tuned.remaining {
            self.scan = remaining;
        }
        self.selected = self
            .scan
            .iter()
            .position(|&ch| ch == tuned.channel)
            .ok_or_else(|| io::Error::other("unexpected Xbox channel"))?;
        if trial && tuned.channel != channel {
            self.cancel_audio_trial();
        }
        Ok(())
    }

    fn association_reply(&mut self, id: u8, peer: Mac, rejoin: Option<Rejoin>) -> io::Result<bool> {
        step(Step::Association);
        let channel = self.channel();
        let mut tx = self
            .adaptive
            .as_ref()
            .filter(|a| a.permissions.delivery)
            .map(|a| a.select(peer, channel));
        // A repeat request must leave the existing station and its queues
        // intact if the response is refused.
        if let Some(current) = self.peers.get(&id) {
            tx = current.tx;
        }
        let mut delivery = tx.map_or(self.io.policy().delivery, adaptive::Tx::delivery);
        let playing = self.other_player(peer);
        match self.stations.admit(&self.io, peer, delivery, playing)? {
            stations::Admission::Ready => (),
            stations::Admission::Unsupported
                if tx == Some(adaptive::Tx::Uapsd) && !self.peers.contains_key(&id) =>
            {
                let Some(adaptive) = &mut self.adaptive else {
                    return Ok(false);
                };
                tx = Some(adaptive.station_refused(peer, channel));
                delivery = ControllerDelivery::HostManaged;
            }
            _ => return Ok(false),
        }
        let kind = if rejoin.is_some() { 0x30 } else { 0x10 };
        let sent = self.reply(peer, kind, &wire::ASSOC_RESPONSE);
        if !matches!(sent, Ok(Some(_))) {
            // A refused repeat leaves the original station and deadline intact.
            if !self.peers.contains_key(&id) {
                self.stations.remove(&self.io, peer)?;
            }
            return sent.map(|_| false);
        }
        diagnose::milestone(diagnose::Milestone::AssociationReply);
        // Only a submitted new association replaces the previous window.
        if let Some(previous) = self.peers.get(&id)
            && previous.mac == peer
            && let Some(adaptive) = &mut self.adaptive
            && let Some(rate) = adaptive.finish_poll_trial(previous, channel)
        {
            if delivery != rate.delivery() {
                // The previous AP station is ours. Release it only after
                // the new association response was actually submitted.
                self.stations.remove(&self.io, peer)?;
                delivery = rate.delivery();
            }
            tx = Some(rate);
        }
        let mut station = Peer::new(self.mac, peer, delivery);
        station.rejoin = rejoin;
        station.tx = tx;
        // The old slot may be gone before its worker ACK arrives. No
        // commands on a new association until that same MAC is released.
        station.route.blocked = self.stations.replies.blocks(peer);
        self.peers.insert(id, station);
        // Do not leave even a short prediction armed until the next
        // housekeeping pass once a second controller has joined.
        if self.io.policy().wake_recovery && self.peers.len() > 1 {
            let now = Instant::now();
            if !self.stations.replies.supported {
                self.setup_retry.clear();
            }
            for (&slot, peer) in &mut self.peers {
                if !self.stations.replies.supported || peer.learning {
                    peer.stop_recovery(slot, now);
                }
            }
        }
        Ok(true)
    }

    fn other_player(&self, peer: Mac) -> bool {
        self.peers
            .values()
            .any(|p| p.mac != peer && p.key.is_some())
    }

    // A management response is specific to this request and channel.
    // Never queue a stale reply or stall other players waiting to retry.
    fn reply(&self, peer: Mac, kind: u16, body: &[u8]) -> io::Result<Option<u64>> {
        match self.submit(peer, kind, body) {
            // A definite refusal concerns this frame only. Protect existing
            // slots from a new request, and live players from another slot's
            // retries. Pairing handles its own submission evidence separately.
            Err(e)
                if self.adaptive.is_some()
                    && unsupported(&e)
                    && (self.other_player(peer)
                        || (self.shared
                            && !self.peers.is_empty()
                            && !self.peers.values().any(|p| p.mac == peer))) =>
            {
                Ok(None)
            }
            result => result,
        }
    }

    fn encryption_reply(&self, peer: Mac, attempt: Confirmation) -> io::Result<Option<u64>> {
        let result = self.reply(peer, 0x70, &wire::ENCRYPT_CONFIRM);
        if self.diagnostic {
            mark(Evidence::EncryptionReply {
                attempt,
                submitted: matches!(result, Ok(Some(_))),
            });
        }
        result
    }

    fn submit(&self, peer: Mac, kind: u16, body: &[u8]) -> io::Result<Option<u64>> {
        let sent = self.io.management(&wire::frame(kind, self.mac, peer, body));
        if let Err(e) = &sent {
            let route = if self.stations.hint == Some(peer) {
                diagnose::Route::TemporaryStation
            } else {
                diagnose::Route::Ap
            };
            diagnose::send_error(route, kind, e);
        }
        match sent {
            Ok(cookie) => Ok(Some(cookie)),
            // A missing netlink response leaves submission uncertain. Wait
            // for a fresh request from the pad instead of replaying the frame.
            Err(e) if tx_rejected(&e) || e.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(e) => {
                eprintln!("Xbox management reply rejected: {e}");
                Err(e)
            }
        }
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    fn confirm_settings(&mut self, guard: &interface::Guard) {
        if self.r.stopping {
            return;
        }
        let channel = self.r.channel();
        let Some(adaptive) = &mut self.r.adaptive else {
            return;
        };
        for (&id, peer) in &mut self.r.peers {
            let tx = peer.tx.unwrap_or(adaptive.initial);
            if !peer.reported
                && self.clients.0.get(&id).is_some_and(|client| {
                    client.mac == peer.mac && client.input_ready() && client.retirement().is_none()
                })
            {
                let reply = if self.pair.last_paired == Some(peer.mac) {
                    self.r
                        .delivery
                        .confirmed
                        .take()
                        .filter(|&(mac, ch, _)| mac == peer.mac && ch == channel)
                        .map(|(_, _, route)| route)
                } else {
                    None
                };
                // Resolve timing only after the first encrypted input. A
                // setup fallback can change the rate after association.
                peer.play = if self.r.wake_timing == recovery::Mode::Cold {
                    calibration::Play::default()
                } else {
                    adaptive.play(peer.mac, channel, tx)
                };
                let elapsed = self.clients.0[&id].last_association.elapsed().as_millis();
                let observation = adaptive.success(
                    peer.mac,
                    channel,
                    tx,
                    peer.play,
                    reply,
                    elapsed.min(u128::from(u32::MAX)) as u32,
                );
                peer.reported = true;
                adaptive.feedback.push(observation);
            } else if peer.reported
                && peer.rated != Some(false)
                && adaptive.permissions.learn
                && adaptive.cacheable
                && !self.read_only
                && let Some(client) = self.clients.0.get(&id)
                && let Some(good) = adaptive::quality(client, channel)
                && peer.rated != Some(good)
                && (!self.r.shared || guard.station_rx.load(Ordering::Relaxed))
            {
                // At most one clean rating and one subsequent degradation
                // per association. A quiet internet connection is neutral.
                adaptive.observe(
                    peer.mac,
                    channel,
                    tx,
                    peer.play,
                    adaptive::Outcome::Quality(good),
                );
                peer.rated = Some(good);
            }
        }
        if !adaptive.feedback.is_empty() {
            if !self.read_only && adaptive.permissions.learn && adaptive.cacheable {
                let mut queue = guard.observations.lock().unwrap();
                let room = (usize::from(super::MAX_SLOTS) * 2).saturating_sub(queue.len());
                queue.extend(
                    adaptive
                        .feedback
                        .drain(..)
                        .filter_map(|mut o| {
                            o.enrolled_at = self.bonds.paired().get(&o.peer)?.enrolled_at;
                            Some(o)
                        })
                        .take(room),
                );
            }
            adaptive.feedback.clear();
        }
    }

    fn confirm_timings(&mut self, guard: &interface::Guard) {
        let channel = self.r.channel();
        let eligible = self.can_recover_replies();
        let solo = self.r.peers.len() == 1;
        let Some(profiles) = &mut self.r.profiles else {
            return;
        };
        for (&id, peer) in &mut self.r.peers {
            if !eligible || !(peer.route.confirmed || (solo && peer.learning)) {
                continue;
            }
            let Some(client) = self.clients.0.get(&id).filter(|client| {
                client.mac == peer.mac && client.input_ready() && client.retirement().is_none()
            }) else {
                continue;
            };
            let (Some(identity), Some(bond)) = (
                client.endpoints.get(&0).and_then(|ep| ep.identity),
                self.bonds.paired().get(&peer.mac),
            ) else {
                continue;
            };
            let context = status::TimingContext {
                mode: profiles.mode,
                channel,
                group_owner: profiles.group_owner,
                station_lowered: profiles.station_lowered,
                driver_rate: peer.driver_rate(&self.r.io),
                vendor: identity.vendor(),
                product: identity.product(),
                firmware: identity.firmware(),
            };
            if peer.route.confirmed {
                // Direct delivery has no host delay. Publish it live and
                // retain the verified fallback offsets already on disk.
                peer.timing_context = Some(context);
            } else {
                if peer.timing_context != Some(context) {
                    if peer.timing_context.is_some() {
                        peer.stop_recovery(id, Instant::now());
                        continue;
                    }
                    peer.timing_context = Some(context);
                    if let Some(replies) = profiles.get(peer.mac, bond.enrolled_at, context) {
                        peer.restore_timings(id, replies);
                    }
                }
                let replies = peer.recovery.timings();
                profiles.update(
                    peer.mac,
                    bond.enrolled_at,
                    status::TimingProfile {
                        context,
                        replies,
                        direct_report_us: None,
                    },
                );
            }
        }
        if !self.read_only {
            profiles.flush(guard);
        }
    }

    fn confirm_channel(&mut self, guard: &interface::Guard) {
        if let Some(next) = guard.take_transition() {
            if let Some(learning) = &mut self.r.audio_channels {
                learning.handoff(matches!(next, interface::Transition::Shared));
            }
            // The station context changed. Never attribute live handoff
            // results to the previous mode's startup settings.
            if let Some(adaptive) = &mut self.r.adaptive {
                adaptive.handoff();
                self.r.delivery.confirmed = None;
                for peer in self.r.peers.values_mut() {
                    peer.before_hello = None;
                }
            }
            if let Some(profiles) = &mut self.r.profiles {
                profiles.mode = match &next {
                    interface::Transition::Independent(_) => status::TimingMode::Independent,
                    interface::Transition::Shared => status::TimingMode::Shared,
                };
                for (&slot, peer) in &mut self.r.peers {
                    peer.route.clear_accessory_hint();
                    peer.stop_recovery(slot, Instant::now());
                }
            }
            // The AP stayed up. Keep the peers, keys and sequence numbers.
            // Only offline operation may select a different channel later.
            let channel = self.r.channel();
            self.r.selected = 0;
            match next {
                interface::Transition::Independent(scan) => {
                    debug_assert_eq!(scan.first(), Some(&channel));
                    self.r.shared = false;
                    guard.playing.store(false, Ordering::Relaxed);
                    self.optimizer = (scan.len() > 1).then(super::channels::Optimizer::default);
                    self.r.scan = scan;
                    self.passive = None;
                }
                interface::Transition::Shared => {
                    self.r.shared = true;
                    self.r.scan = vec![channel];
                    self.optimizer = None;
                    self.passive = Some(Default::default());
                }
            }
        }
        // Follow both startup and live handoffs. The receive loop calls
        // this before its first packet and after each station transition.
        let channel = self.r.channel();
        self.r.split = self.r.shared
            && guard
                .watch
                .as_ref()
                .is_some_and(|w| w.station_channel(channel) != channel);
        self.confirm_settings(guard);
        self.confirm_timings(guard);
        if let Some(watch) = &guard.watch {
            let live = (!self.r.shared || self.passive.is_some())
                && self.clients.0.values().any(super::Client::connected);
            watch.controller(live.then(|| self.r.channel()));
            // During a scan a saved controller can reach association but
            // never finish discovery. Do not grant handoff privileges to
            // that station until setup actually succeeds.
            guard.offline_setup.store(
                !self.read_only
                    && !self.r.shared
                    && !self.r.stopping
                    && self
                        .r
                        .peers
                        .values()
                        .any(|p| p.setup && self.bonds.paired().contains_key(&p.mac)),
                Ordering::Relaxed,
            );
        }
        if let Some(passive) = &self.passive {
            guard.playing.store(
                !self.read_only
                    && !self.r.stopping
                    && (((self.pair.opened_at.is_some() || self.pair.candidate.is_some())
                        && Instant::now() < self.pair.until)
                        || self.clients.0.values().any(|c| c.retirement().is_none())),
                Ordering::Relaxed,
            );
            if let Some(quality) = passive.stats.quality {
                guard.quality.store(quality as u8, Ordering::Relaxed);
            }
            return;
        }
        let confirmed = &guard.confirmed_channel;
        let channel = self.r.channel();
        if confirmed.load(Ordering::Relaxed) != channel
            && !self
                .r
                .audio_channels
                .as_ref()
                .is_some_and(|a| a.testing(channel))
            && self.clients.0.values().any(super::Client::input_ready)
        {
            self.r.scan[..=self.r.selected].rotate_right(1);
            self.r.selected = 0;
            confirmed.store(channel, Ordering::Relaxed);
        }
    }

    // The stock radio has no firmware queue for sleeping pads. Supersede
    // outstanding work and deliver shutdown in each pad's own wake windows.
    fn prepare_sleep(&mut self) -> io::Result<()> {
        self.r.close_reply_station()?;
        self.r.stations.cancel_install(&self.r.io)?;
        // The wake listener can take over only a closed beacon. Cancel
        // pairing before draining outputs so no invitation survives sleep.
        if self.pair.opened_at.is_some() || self.pair.candidate.is_some() {
            self.end_pairing(status::PairingFeedback::Cancelled)?;
        }
        for peer in self.r.peers.values_mut() {
            peer.pending.get_mut().clear();
            peer.defer_first_poll.set(false);
            peer.tx_failure.set(None);
        }
        for (&id, client) in &mut self.clients.0 {
            client.stop_outputs(id, self.r);
        }
        self.request_power_off()?;
        self.r.stopping = true;
        Ok(())
    }

    fn sleep_packet(&mut self, bytes: &mut [u8], now: Instant) -> io::Result<()> {
        let Ok(frame) = frames::parse(bytes, self.r.mac, self.r.io.policy().monitor) else {
            return Ok(());
        };
        // Accept only wake windows. Never admit a new station, advance a
        // handshake or publish input while waiting at the sleep barrier.
        if !matches!(frame.kind, Kind::Poll { .. } | Kind::Data(..))
            || !self
                .r
                .peers
                .values()
                .any(|p| p.mac == frame.peer && p.shutdown_pending())
        {
            return Ok(());
        }
        // receive_wifi already handles QoS polls and verifies CCMP. Data
        // opens a window only after the usual per-TID replay check.
        if let Some(Event::Gip(id, mac, true, _, _, pn)) = self.receive_wifi(frame, None, now)?
            && let Some(client) = self.clients.matched(id, mac, now)
            && client.link == super::Link::Encrypted
            && client.fresh(pn)
            && let Some(peer) = self.r.peers.get_mut(&id)
        {
            peer.respond(&self.r.io, now, false, false)?;
        }
        Ok(())
    }

    fn receive_wifi<'a>(
        &mut self,
        Incoming {
            peer, signal, kind, ..
        }: Incoming<'a>,
        cookie: Option<u64>,
        now: Instant,
    ) -> io::Result<Option<Event<'a>>> {
        let multiple = !self.r.stopping && self.r.peers.len() > 1;
        let retry = self.r.setup_retry.get(&peer).copied().filter(|r| {
            now < r.until && r.channel == self.r.channel() && self.can_recover_replies()
        });
        let Some((&slot, station)) = self.r.peers.iter_mut().find(|(_, p)| p.mac == peer) else {
            if matches!(kind, Kind::Poll { .. } | Kind::Data(..)) {
                self.r.io.rejected(Rejection::UnknownPeer);
            }
            return Ok(None);
        };
        // A saved identity lets the first polls use the same timing as
        // the rest of discovery. Prefer the live Hello once it arrives.
        // This affects only optional empty replies, never admission.
        if station.setup
            && self.r.io.policy().series_wake_replies
            && self.r.wake_timing != recovery::Mode::Cold
            && station.delivery == ControllerDelivery::HostManaged
        {
            let device = self
                .clients
                .0
                .get(&slot)
                .and_then(|c| c.endpoints.get(&0)?.identity)
                .map(|id| (id.vendor(), id.product()))
                .or_else(|| self.bonds.credential(peer).map(|b| (b.vendor, b.product)));
            station.series_default = device == Some((0x045e, 0x0b12));
            if station.series_default {
                station.next_empty = None;
            }
        }
        if let Some(retry) = retry
            && station.setup
            && !station.setup_recovery
            && station.delivery == ControllerDelivery::HostManaged
            && self.bonds.paired().contains_key(&peer)
        {
            station.setup_recovery = true;
            // Single-attempt empties on the retry provide no TX status.
            // Carry only the measured symptom, never a schedule or key.
            station.route.retry_late = retry.late;
            station.recovery.retried_setup();
            station.next_empty = None;
            self.r.setup_retry.remove(&peer);
            session_info!(
                "Slot {slot} · Adaptive timing · retry setup with single-attempt empty replies"
            );
        }
        let event = match kind {
            // The first TID 7 frame precedes the discovery probe. The
            // adapter starts its replies at the regular TID 1 polls.
            Kind::Poll {
                tid,
                seq,
                retry,
                more_data,
            } => {
                // One poll grants one receive window, even if the radio
                // sends several copies before hearing our ACK.
                if station.last_poll.replace((tid, seq)) == Some((tid, seq)) && retry {
                    if let Some(trace) = station.protected_setup.get_mut() {
                        if trace.repeated_polls == 0 {
                            mark(Evidence::FirstRx {
                                kind: SetupRx::RepeatedPoll,
                                signal_dbm: signal,
                            });
                        }
                        trace.repeated_polls = trace.repeated_polls.saturating_add(1);
                    }
                    self.r.io.rejected(Rejection::RepeatPoll);
                    return Ok(None);
                }
                if station
                    .protected_setup
                    .get()
                    .is_some_and(|trace| station.polls == trace.polls_before)
                {
                    mark(Evidence::FirstRx {
                        kind: SetupRx::Poll,
                        signal_dbm: signal,
                    });
                }
                station.polls = station.polls.saturating_add(1);
                if station.polls != 1 || tid != 7 || !station.pending.get_mut().is_empty() {
                    // A poll already queued alongside the confirmation can
                    // put Pause in the management reply's wake window.
                    // Give that window to the reply alone in the Elite trial.
                    if station.defer_first_poll.take()
                        && let Some(client) = self.clients.0.get_mut(&slot)
                        && let Some(id) = client.endpoints.get(&0).and_then(|ep| ep.identity)
                        && id.original_elite()
                    {
                        station.last_seen = now;
                        client.rx_stats.wake(now);
                        if let Some(trace) = station.protected_setup.get_mut() {
                            trace.deferred_poll = true;
                        }
                        return Ok(None);
                    }
                    // Only an empty host-managed window can arm an idle
                    // Identify retry or carry an early cumulative ACK.
                    if !self.r.stopping
                        && station.delivery == ControllerDelivery::HostManaged
                        && station.pending.get_mut().is_empty()
                        && let Some(client) = self.clients.matched(slot, peer, now)
                    {
                        if station.setup {
                            if let Some((protected, ack)) = client.empty_setup_poll(now) {
                                station.queue(self.r.mac, protected, &ack)?;
                            }
                        } else if !station.route.blocked && client.connected() {
                            // Use a fresh wake and the endpoint's normal sequence.
                            // At most one accessory can use this otherwise idle poll.
                            for (&index, ep) in client.endpoints.range_mut(1..) {
                                if let Some(request) = ep
                                    .audio
                                    .as_mut()
                                    .and_then(|audio| audio.retry_format_on_poll(now))
                                {
                                    let packet = ep.packet(index, 8, crate::gip::SYSTEM, &request);
                                    station.queue(self.r.mac, true, &packet)?;
                                    break;
                                }
                            }
                        }
                    }
                    let last = station.last_seen;
                    let sequence = station.sequence.get();
                    let rate = station.tx;
                    // The last input before rest can have More Data set.
                    // Use the current poll's flag for idle reply spacing
                    // and for deciding whether this wake can yield audio.
                    if !station.setup
                        && (station.route.shared_stereo || station.tracking_stereo_input())
                    {
                        station.more_data = more_data;
                    }
                    station.respond(&self.r.io, now, multiple, self.r.split && !self.r.stopping)?;
                    // Only a saved pad with pairing closed can start a trial.
                    // U-APSD answers empty polls without a host submission.
                    if station.tx.is_some() && station.no_setup_data() {
                        if now.saturating_duration_since(last) >= Duration::from_millis(100)
                            || station.tx != rate
                            || (station.delivery == ControllerDelivery::HostManaged
                                && sequence == station.sequence.get())
                            || self.pair.opened_at.is_some()
                            || self.pair.candidate.is_some()
                            || self.r.diagnostic
                            || self.r.calibrate
                            || self.r.stopping
                            || !self.bonds.paired().contains_key(&peer)
                        {
                            station.before_hello = None;
                        } else {
                            let (_, count) = station.before_hello.get_or_insert((now, 0));
                            *count = count.saturating_add(1);
                        }
                    }
                    if let Some(client) = self.clients.0.get_mut(&slot) {
                        client.rx_stats.wake(now);
                    }
                }
                None
            }
            Kind::Disconnect => Some(Event::Disassociate(slot, peer)),
            Kind::Confirm => Some(Event::Encrypt(slot, peer)),
            Kind::Sent(reply @ (Reply::Encryption | Reply::PaddedEncryptionFailure), acked) => {
                let Some(client) = self.clients.matched(slot, peer, now) else {
                    return Ok(None);
                };
                let EncryptionReply::AwaitingAck(pending) = station.encryption_reply.get() else {
                    return Ok(None);
                };
                if cookie.is_some_and(|id| id != pending) {
                    return Ok(None);
                }
                diagnose::status(ReplyKind::Encryption, acked, cookie.is_some(), None);
                if let Some(trace) = station.protected_setup.get_mut() {
                    trace.first_ack = Some(acked);
                    trace.padded_failure = reply == Reply::PaddedEncryptionFailure;
                }
                station.encryption_reply.set(EncryptionReply::Closed);
                // Even one accepted CCMP packet proves the pad switched.
                // Keep the existing discovery deadline and any queued work.
                if !acked && client.awaiting_discovery() && client.counters.is_none() {
                    let spent = self.r.io.policy().monitor == MonitorLayout::SlimReceiver
                        && station.setup
                        && station.pending.get_mut().is_empty();
                    let defer_log = self.r.io.policy().prioritize_input
                        || reply == Reply::PaddedEncryptionFailure;
                    if !defer_log {
                        eprintln!(
                            "Slot {slot} · Driver reported no ACK for the encryption reply. Retrying once."
                        );
                    }
                    // Keep potentially blocking log writes out of the reply window.
                    let accepted = self
                        .r
                        .encryption_reply(peer, Confirmation::NegativeAckRetry)?
                        .is_some();
                    // A late miss can arrive after the slim receiver spent
                    // every initial Elite discovery window. Repeat the same
                    // protected request with fresh sequences on future polls.
                    // Never reset the timer, replace a retry or retry START.
                    if accepted
                        && spent
                        && let Some(ep) = client.endpoints.get_mut(&0)
                        && ep.auth_version == Some(1)
                        && ep
                            .identity
                            .is_some_and(crate::gip::Identity::original_elite)
                        && ep.request.as_ref().is_some_and(|r| !r.retrying())
                    {
                        let route = super::Route {
                            id: slot,
                            index: 0,
                            transmit: &|data, delivery| {
                                self.r.submit_gip(slot, peer, true, data, delivery)
                            },
                        };
                        ep.identify_while_idle(&route)?;
                    }
                    if defer_log {
                        let outcome = if accepted { "submitted" } else { "unconfirmed" };
                        let padding = if reply == Reply::PaddedEncryptionFailure {
                            " (four extra zero bytes in TX report)"
                        } else {
                            ""
                        };
                        eprintln!(
                            "Slot {slot} · Driver reported no ACK for the encryption reply{padding}. One retry {outcome}."
                        );
                    }
                }
                None
            }
            Kind::Data(header, body) if header[1] & 0x40 != 0 => {
                let Some(key) = &station.key else {
                    self.r.io.rejected(Rejection::NoKey);
                    return Ok(None);
                };
                let body_bytes = body.len();
                let opened = key.open(header, body);
                if let Some(trace) = station.protected_setup.get_mut() {
                    trace.frame(header, body_bytes, signal, opened.as_ref().err().copied());
                }
                let Ok((pn, data)) = opened else {
                    self.r.io.rejected(Rejection::InvalidProtected);
                    return Ok(None);
                };
                // Consume this packet's More Data bit only after the normal
                // per-TID replay check in Session::handle.
                station.more_data = header[1] & 0x20 != 0;
                Some(Event::Gip(slot, peer, true, data, signal, Some(pn)))
            }
            Kind::Data(header, body) if station.key.is_none() => {
                // The monitor can see retries that a normal station would
                // suppress. They are not a new wake window or a new GIP
                // message. A first copy may itself have the retry bit set.
                let tid = usize::from(header[24] & 15);
                let seq = u16::from_le_bytes([header[22], header[23]]) >> 4;
                if header[1] & 8 != 0 && station.last_setup_seq[tid] == Some(seq) {
                    self.r.io.rejected(Rejection::RepeatSetup);
                    return Ok(None);
                }
                station.last_setup_seq[tid] = Some(seq);
                // An original Xbox One pad can answer START with a primary
                // report even when the separate active status was lost. Its
                // contents never reach the gamepad. Only start authentication
                // after accepted metadata and an actual START submission.
                if station.start_sent
                    && matches!(body, [0x20, 0, _, 14, ..])
                    && body.len() == 18
                    && let Some(client) = self.clients.matched(slot, peer, now)
                    && matches!(client.link, super::Link::Open { .. })
                    && let Some(ep) = client.endpoints.get_mut(&0)
                    && ep
                        .identity
                        .is_some_and(crate::gip::Identity::original_xbox_one)
                {
                    // A lost Pause can leave stick reports competing with
                    // the next fragment. Retry once only if reports persist
                    // into a stalled transfer and no ACK or command is due.
                    let retry_pause = !station.pause_retried
                        && ep.authentication_retrying(now)
                        && station.pending.get_mut().is_empty();
                    station.pause_retried |= retry_pause;
                    let route = super::Route {
                        id: slot,
                        index: 0,
                        transmit: &|bytes, delivery| {
                            self.r.submit_gip(slot, peer, false, bytes, delivery)
                        },
                    };
                    if retry_pause {
                        ep.send(&route, 5, crate::gip::SYSTEM, &[1])?;
                    } else {
                        ep.acknowledge_start(&route, &mut self.trigger_test, now)?;
                    }
                }
                Some(Event::Gip(slot, peer, false, body, signal, None))
            }
            Kind::Data(..) => {
                if let Some(trace) = station.protected_setup.get_mut() {
                    timing::ProtectedSetup::receive(&mut trace.clear, SetupRx::Clear, signal);
                }
                self.r.io.rejected(Rejection::UnexpectedClear);
                None
            }
            _ => None,
        };
        Ok(event)
    }
}

impl<T: Air> Wireless for Wifi<T> {
    fn bssid(&self) -> Mac {
        self.mac
    }
    fn channel(&self) -> u8 {
        self.scan[self.selected]
    }
    fn timing_profile(&self) -> Option<status::TimingProfile> {
        if self.split || self.peers.len() != 1 {
            return None;
        }
        let peer = self.peers.values().next()?;
        if peer.route.enabled {
            return peer.direct_profile();
        }
        let replies = peer.recovery.timings();
        (peer.learning && replies != status::Timings::default()).then_some(status::TimingProfile {
            context: peer.timing_context?,
            replies,
            direct_report_us: None,
        })
    }
    fn live_controllers(&self) -> BTreeMap<u8, status::TimingProfile> {
        if self.split || self.peers.len() < 2 {
            return BTreeMap::new();
        }
        self.peers
            .iter()
            .filter_map(|(&slot, peer)| Some((slot, peer.direct_profile()?)))
            .collect()
    }
    fn usb_stats(&self) -> Option<crate::usb::Stats> {
        None
    }
    fn led(&self, mode: u8) -> io::Result<()> {
        if let Some(indicator) = &self.indicator {
            indicator.store(mode, Ordering::Relaxed);
        }
        Ok(())
    }
    fn alternatives(&self) -> impl Iterator<Item = u8> {
        self.scan[self.selected + 1..]
            .iter()
            .chain(&self.scan[..self.selected])
            .copied()
    }
    fn tune(&mut self, channel: u8, pairing: bool) -> io::Result<()> {
        // A directed optimization must land on the exact channel it reports.
        self.retune(channel, pairing, false)
    }
    fn next_channel(&mut self, pairing: bool) -> io::Result<()> {
        let next = self.alternatives().next();
        if let Some(channel) = next {
            let previous = self.channel();
            self.retune(channel, pairing, true)?;
            if !pairing
                && self.channel() != previous
                && let Some(learning) = &mut self.audio_channels
            {
                learning.left_first_dwell(previous);
            }
        }
        Ok(())
    }
    fn restore_preferred_channel(&mut self) -> io::Result<()> {
        self.retune(self.scan[0], false, true)?;
        if self.peers.is_empty() {
            self.cancel_audio_trial();
        }
        Ok(())
    }
    fn pairing(&self, enabled: bool) -> io::Result<()> {
        self.io.beacon(enabled)
    }
    fn pair(&mut self, peer: Mac) -> io::Result<bool> {
        self.submit_pairing(peer)
    }
    fn reset_pairing(&mut self, opening: bool, candidate: Option<Mac>) -> io::Result<()> {
        if opening {
            self.rejoins.clear();
            self.split_setup_departure = None;
        }
        // Cancel on opening, even if no packet arrives before expiry or
        // a pending station install completes after the invitation closes.
        if opening && let Some(adaptive) = &mut self.adaptive {
            adaptive.cancel_poll_trials();
            for peer in self.peers.values_mut() {
                peer.before_hello = None;
            }
        }
        // A saved pad still passes normal admission after an invitation
        // closes. It must send a new request before reconnecting.
        if let Some(peer) = candidate {
            self.stations.invalidate(peer);
        }
        self.stations.release_hint(&self.io)
    }
    fn associate(&mut self, id: u8, peer: Mac) -> io::Result<bool> {
        self.association_reply(id, peer, None)
    }
    fn disassociate(&self, peer: Mac) -> io::Result<()> {
        // Always finish local teardown even if the peer cannot be notified.
        self.reply(peer, 0xa0, &[1, 0]).map(drop)
    }
    fn power_off_unpaired(&mut self, id: u8, peer: Mac, packet: &[u8]) -> io::Result<()> {
        let station = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        let mut frame = station.encode(self.mac, true, packet)?;
        frame[22..24].copy_from_slice(&station.sequence.get().to_le_bytes());
        self.stations
            .queue_power_off(peer, frame, station.driver_rate(&self.io));
        Ok(())
    }
    fn forget(&mut self, peer: Mac) {
        if let Some(profiles) = &mut self.profiles {
            profiles.forget(peer);
        }
        self.setup_retry.remove(&peer);
        self.rejoins.remove(&peer);
        self.stations.invalidate(peer);
        if self
            .delivery
            .confirmed
            .is_some_and(|(mac, _, _)| mac == peer)
        {
            self.delivery.confirmed = None;
        }
        if let Some(adaptive) = &mut self.adaptive {
            adaptive.forget(peer);
        }
    }
    fn discovery_status(&self, id: u8) -> Option<DiscoveryStatus> {
        if !self.adaptive.as_ref()?.permissions.pre_hello_recovery {
            return None;
        }
        let peer = self.peers.get(&id)?;
        let no_data = peer.no_setup_data();
        Some(DiscoveryStatus {
            before_hello: if no_data {
                peer.setup_stage()
            } else {
                "received setup data without a valid controller Hello"
            },
            stalled: no_data && peer.sustained_polls(),
        })
    }
    fn identify_timeout(&mut self, id: u8) -> Option<&'static str> {
        let current = self.channel();
        let adaptive = self.adaptive.as_mut()?;
        let peer = self.peers.get(&id)?;
        // The OEM MT7922 already has Identify retries. Keep those
        // independent of the new discovery reporting and poll recovery.
        let detailed = adaptive.permissions.pre_hello_recovery;
        let Some(tx) = peer.identify_sent else {
            return detailed
                .then_some("received Hello but no Identify was submitted before timeout");
        };
        if peer.key.is_none()
            && adaptive.identify_timeout(peer.mac, current, tx)
            && self.peers.len() == 1
        {
            // Only reorder a future idle scan. Never move a live link,
            // shorten the dwell or displace the preferred return channel.
            self.prioritize_other_band();
        }
        detailed.then_some("submitted Identify after Hello but initial metadata did not complete")
    }
    fn remove(&mut self, id: u8) -> io::Result<()> {
        let Some(mut peer) = self.peers.remove(&id) else {
            return Ok(());
        };
        // With other players present the normal worker loop will drain
        // only the missing entry, without blocking the remaining polls.
        if self.peers.is_empty() {
            self.close_reply_station()?;
        }
        peer.finish_setup(false);
        mark(Evidence::Removed { polls: peer.polls });
        self.stations.release_peer(&self.io, peer.mac)?;
        let channel = self.channel();
        if !self.stopping
            && let Some(adaptive) = &mut self.adaptive
        {
            adaptive.finish_poll_trial(&peer, channel);
        }
        if self.io.policy().diagnostics && peer.setup && !self.stopping {
            let stage = match peer.tx {
                Some(tx) if peer.no_setup_data() => tx.description(),
                _ => peer.setup_stage(),
            };
            eprintln!(
                "Slot {id} · Wi-Fi setup ended on channel {} · {stage} · {} polls",
                self.channel(),
                peer.polls
            );
        }
        Ok(())
    }
    fn received(&mut self, id: u8, at: Instant, data: &[u8]) -> io::Result<()> {
        // Session has already checked the link state and replay counter.
        let multiple = !self.stopping && self.peers.len() > 1;
        if let Some(peer) = self.peers.get_mut(&id) {
            // Fresh data proves the controller has switched. Use its
            // window immediately, including for protected fragment ACKs.
            peer.defer_first_poll.set(false);
            if let Some(trace) = peer.protected_setup.get_mut() {
                timing::ProtectedSetup::receive(&mut trace.fresh, SetupRx::Fresh, None);
            }
            // While sticks are moving, a report can signal queued system
            // messages. Answer this wake promptly so the pad can release
            // them. Their GIP ACKs go out on the next regular wake.
            if peer.more_data
                && !peer.setup
                && !peer.every_wake()
                && peer.delivery == ControllerDelivery::HostManaged
            {
                peer.next_empty = Some(at);
            }
            // During slow polling the next trigger can be 65 ms away.
            // Let the session enqueue the requested ACK in this window.
            let idle_request = peer.slow_wake(at)
                && data
                    .starts_with(&[crate::gip::KEEPALIVE, crate::gip::SYSTEM | crate::gip::ACME]);
            if idle_request || ((peer.setup || data.first() == Some(&4)) && peer.setup_window(data))
            {
                self.response_window = Some(id);
            } else {
                peer.respond_to(&self.io, at, multiple, self.split && !self.stopping, data)?;
            }
        }
        Ok(())
    }
    fn install_key(&mut self, id: u8, key: &[u8; 16], pn: u64) -> io::Result<()> {
        let station = self
            .peers
            .get_mut(&id)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        if station.key.is_some() {
            return Err(io::Error::other("duplicate Wi-Fi link key installation"));
        }
        station.key = Some(ccmp::Key::new(key, pn)?);
        step(Step::Encryption);
        Ok(())
    }
    fn enable_encryption(&self, id: u8, peer: Mac) -> io::Result<bool> {
        let Some(station) = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer && p.key.is_some())
        else {
            return Err(io::Error::other("missing Wi-Fi link key"));
        };
        let first = station.encryption_reply.get() == EncryptionReply::Unsent;
        let attempt = if first {
            Confirmation::Initial
        } else {
            Confirmation::RepeatedRequest
        };
        let Some(cookie) = self.encryption_reply(peer, attempt)? else {
            return Ok(false);
        };
        if first && self.defer_elite_poll && self.io.policy().monitor == MonitorLayout::SlimReceiver
        {
            station.defer_first_poll.set(true);
        }
        if self.diagnostic && first {
            station.protected_setup.get_or_init(|| {
                Box::new(timing::ProtectedSetup {
                    polls_before: station.polls,
                    ..Default::default()
                })
            });
        }
        // A successfully submitted response to a repeated request already
        // replaces the first reply. Never rearm its automatic retry.
        station
            .encryption_reply
            .set(match station.encryption_reply.get() {
                EncryptionReply::Unsent => EncryptionReply::AwaitingAck(cookie),
                _ => EncryptionReply::Closed,
            });
        // The pad has accepted Security Complete. Retire its cleartext
        // retries but keep protected traffic on a duplicate confirmation.
        station
            .pending
            .borrow_mut()
            .retain(peer::Command::protected);
        Ok(true)
    }
    fn submit_gip(
        &self,
        id: u8,
        peer: Mac,
        secure: bool,
        data: &[u8],
        delivery: crate::gip::Delivery,
    ) -> io::Result<()> {
        let station = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        if self.stopping {
            if station.route.blocked {
                return Err(io::Error::other("Wi-Fi command path unavailable"));
            }
            station.transmit(&self.io, &mut station.encode(self.mac, secure, data)?)?;
            delivery.submitted(Instant::now());
            return Ok(());
        }
        station.enqueue(self.mac, secure, data, delivery, Instant::now())
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    fn wifi_packet(&mut self, bytes: &mut [u8], now: Instant) -> io::Result<()> {
        match frames::parse(bytes, self.r.mac, self.r.io.policy().monitor) {
            Ok(frame) => self.wifi_frame(frame, None, now),
            Err(reason) => {
                if self.r.calibrate
                    && reason == Rejection::TxCopy
                    && let Some(peer) = self.r.peers.values_mut().next()
                    && let Some(meter) = &mut peer.meter
                    && meter.status(bytes, self.r.mac, peer.mac).is_some()
                {
                    return Ok(());
                }
                if reason == Rejection::TxCopy
                    && self.can_recover_replies()
                    && let Some((recipient, seq, ack, retries)) =
                        calibration::empty_status(bytes, self.r.mac)
                    && let Some(peer) = self.r.peers.values_mut().find(|p| p.mac == recipient)
                    && !peer.skip_empty
                {
                    peer.recovery
                        .status(seq, ack && retries.unwrap_or(0) == 0, now);
                    return Ok(());
                }
                self.r.io.rejected(reason);
                if self.r.diagnostic
                    && reason == Rejection::TxCopy
                    && let Some(target) = self.r.target
                    && let Some(copy) = diagnose::MonitorCopy::inspect(
                        bytes,
                        self.r.mac,
                        target,
                        self.r.io.policy().monitor,
                    )
                {
                    mark(Evidence::UnmatchedTx { copy });
                }
                Ok(())
            }
        }
    }

    fn wifi_status(&mut self, report: feedback::Report, now: Instant) -> io::Result<()> {
        self.wifi_frame(
            Incoming {
                peer: report.peer,
                signal: None,
                mhz: None,
                kind: Kind::Sent(report.reply, report.acked),
            },
            Some(report.cookie),
            now,
        )
    }

    fn xbox_one_recovery(&self, peer: Mac) -> bool {
        // The bounded retry before Hello needs no direct reply station.
        // can_time_playback admits only monitored splits. Direct replies
        // still require can_recover_replies on a single channel.
        self.r.shared
            && self.r.wake_timing == recovery::Mode::Automatic
            && self.r.io.policy().xbox_one_recovery
            && pairing::band(self.r.channel()) == 1
            && self.can_time_playback()
            && self
                .bonds
                .credential(peer)
                .is_some_and(|b| (b.vendor, b.product) == (0x045e, 0x02d1))
    }

    fn wifi_frame(
        &mut self,
        frame: Incoming<'_>,
        cookie: Option<u64>,
        now: Instant,
    ) -> io::Result<()> {
        // The monitor socket survives AP restarts. A queued request from the
        // previous channel must not reserve an invitation or hold up a scan.
        if self.r.peers.is_empty()
            && self.r.scan.len() > 1
            && frame
                .mhz
                .is_some_and(|mhz| u32::from(mhz) != interface::frequency(self.r.channel()))
        {
            self.r.io.rejected(Rejection::OldChannel);
            return Ok(());
        }
        let peer = frame.peer;
        if self.r.diagnostic {
            if self.r.target.is_some_and(|mac| mac != peer) {
                return Ok(());
            }
            if self.pair.accepts(now) {
                // A powered-on saved pad must not claim a first-use trial
                // before the user actually presses sync.
                if let Kind::Associate { power_on } = frame.kind
                    && self.bonds.admits(peer, now)
                {
                    if power_on && self.r.io.policy().prepare_first_pairing {
                        diagnose::milestone(diagnose::Milestone::PowerOn);
                        return self.prepare_early_reply(peer, now);
                    }
                    return Ok(());
                }
                match frame.kind {
                    Kind::Probe => diagnose::milestone(diagnose::Milestone::Probe),
                    Kind::Associate { power_on: true } => {
                        diagnose::milestone(diagnose::Milestone::PowerOn)
                    }
                    _ => (),
                }
            }
            if self.r.target.is_none()
                && (matches!(frame.kind, Kind::Pair { .. }) && self.pair.accepts(now)
                    || matches!(frame.kind, Kind::Associate { .. }) && self.bonds.admits(peer, now))
            {
                self.r.target = Some(peer);
            }
        }
        // The isolated hardware trial may only answer the owner's pads.
        // Enrollment still starts empty and verifies the full credential.
        #[cfg(test)]
        if self
            .r
            .trial_peers
            .as_ref()
            .is_some_and(|peers| !peers.contains(&peer))
        {
            return Ok(());
        }
        if self
            .r
            .stations
            .consume_power_off(&self.r.io, peer, &frame.kind, now)?
        {
            return Ok(());
        }
        if matches!(frame.kind, Kind::Pair { .. } | Kind::Disconnect) {
            self.r.stations.invalidate(peer);
        }
        if matches!(frame.kind, Kind::Pair { .. } | Kind::Associate { .. }) {
            self.r.rejoins.remove(&peer);
        }
        let candidate = self.pair.candidate == Some(peer) && self.bonds.invited(peer, now);
        let invited = candidate && self.clients.existing_slot(peer).is_none();
        let power_on = matches!(frame.kind, Kind::Associate { power_on: true });
        let event = match frame.kind {
            Kind::Sent(Reply::Pairing(tx), acked)
                if invited || (acked && candidate && self.r.retry_missed()) =>
            {
                return self.pairing_status(peer, tx, acked, cookie, now);
            }
            Kind::Sent(stage @ (Reply::Association | Reply::Reassociation), acked)
                if self.clients.existing_slot(peer).is_some() =>
            {
                diagnose::status(ReplyKind::Association, acked, cookie.is_some(), None);
                if !acked {
                    eprintln!("Controller did not acknowledge the {stage:?} reply.");
                }
                None
            }
            Kind::Sent(Reply::Playback { sequence, len }, acked) => {
                if self.can_time_playback()
                    && self.r.io.policy().observe_stereo()
                    && let Some(id) = self.clients.existing_slot(peer)
                    && let Some(station) = self.r.peers.get_mut(&id)
                {
                    station.playback_status(sequence, len, acked, now);
                }
                return Ok(());
            }
            Kind::Sent(Reply::Metadata { sequence, request }, acked) => {
                if let Some(id) = self.clients.existing_slot(peer)
                    && let Some(station) = self.r.peers.get_mut(&id)
                {
                    diagnose::status(ReplyKind::Identify, acked, cookie.is_some(), None);
                    if acked {
                        station.acknowledge_identify(sequence, request);
                    } else {
                        eprintln!(
                            "Slot {id} · Controller did not acknowledge the metadata request."
                        );
                    }
                }
                None
            }
            Kind::Pair { sequence, retry } => {
                return self.pairing_request(peer, sequence, retry, frame.signal, now, invited);
            }
            // The saved controller can immediately return to the remembered
            // receiver. Wait for its sync before accepting another link.
            Kind::Associate { .. } if invited && self.r.delivery.waiting_for_sync(now) => {
                return Ok(());
            }
            Kind::Associate { power_on: true } if !self.bonds.admits(peer, now) => {
                // No association response or admission before sync.
                return self.prepare_early_reply(peer, now);
            }
            Kind::Associate { .. } => {
                // Until the first poll or Hello, a duplicate can mean the
                // AP reply was lost. Answer without renewing the slot or
                // resetting discovery. Later requests use normal admission.
                if let Some(id) = self.clients.existing_slot(peer)
                    && let Some(station) = self.r.peers.get(&id)
                    && station.polls == 0
                    && self.clients.0[&id].endpoints.is_empty()
                    && matches!(self.clients.0[&id].link, super::Link::Open { deadline } if now < deadline)
                    && self.bonds.admits(peer, now)
                {
                    if self.r.reply(peer, 0x10, &wire::ASSOC_RESPONSE)?.is_some()
                        && self.r.peers.len() == 1
                        && self
                            .r
                            .adaptive
                            .as_ref()
                            .is_some_and(|a| a.permissions.channel && a.cacheable)
                        && self.pair.opened_at.is_none()
                        && self.pair.candidate.is_none()
                        && self.bonds.paired().contains_key(&peer)
                    {
                        // Repeated association with zero polls is different
                        // from a working receive path with no Hello. Only
                        // change the order of a future idle scan.
                        let peer = self.r.peers.get_mut(&id).unwrap();
                        peer.repeats = peer.repeats.saturating_add(1);
                        if peer.repeats == 2 {
                            self.r.prioritize_other_band();
                        }
                    }
                    return Ok(());
                }
                Some(Event::Associate(peer))
            }
            // During a gap the pad probes and requests reassociation before
            // starting over. A management frame never resets the keys, CCMP
            // counters, input device or the deadline for fresh traffic.
            Kind::Reassociate if self.clients.existing_slot(peer).is_some() => {
                // Management submissions temporarily restore the basic rate.
                let shared_one = self.xbox_one_recovery(peer) && self.r.io.fast_playback();
                self.r.reply(peer, 0x30, &wire::ASSOC_RESPONSE)?;
                if self.can_recover_replies()
                    && let Some(station) = self.r.peers.values_mut().find(|p| p.mac == peer)
                {
                    // During stereo a brief gap can prompt a reassociation
                    // while the direct route still carries fresh reports.
                    // Keep a proven path until the normal silence cutoff.
                    if !(shared_one && station.route.shared_stereo && station.route.confirmed) {
                        station.reassociation(now);
                    }
                }
                None
            }
            // On a busy shared MT7922 an original Xbox One can leave just
            // after the association response, then ask to rejoin in the
            // next few seconds. A saved address alone is insufficient.
            Kind::Reassociate => {
                let dispatch = Instant::now();
                if let Some(mut retry) = self.r.rejoins.remove(&peer)
                    && now.max(dispatch) < retry.until
                    && self.xbox_one_recovery(peer)
                {
                    retry.remaining -= 1;
                    self.accept_association(peer, now, dispatch, |r, id, mac| {
                        r.association_reply(id, mac, Some(retry))
                    })?;
                }
                return Ok(());
            }
            Kind::Probe
                if self
                    .clients
                    .existing_slot(peer)
                    .is_none_or(|slot| self.clients.0[&slot].link == super::Link::Encrypted) =>
            {
                let pairing = self.pair.accepts(now)
                    || (invited && self.pair.retry_beacon.is_some_and(|b| now < b.until));
                let admitted = self.bonds.admits(peer, now);
                if !pairing && !admitted {
                    return Ok(());
                }
                // Once reserved, only the candidate sees a directed retry
                // invitation. A probe never grants admission.
                let beacon = wire::beacon_frame(self.r.mac, self.r.channel(), pairing);
                // Unpaired probes cannot hold the scan on one channel.
                if self.r.reply(peer, 0x50, &beacon[24..])?.is_some() && admitted {
                    self.pair.activity(now);
                    if let Some(learning) = &mut self.r.audio_channels {
                        learning.activity();
                    }
                }
                None
            }
            _ => self.receive_wifi(frame, cookie, now)?,
        };
        if let Some(event) = event {
            if let Event::Disassociate(id, _) = event
                && let Some(c) = self.clients.matched(id, peer, now)
                && matches!(c.link, super::Link::Open { .. })
            {
                if self.r.split
                    && self.pair.opened_at.is_none()
                    && self.pair.candidate.is_none()
                    && self.bonds.paired().contains_key(&peer)
                {
                    self.r.split_setup_departure = Some(now);
                }
                if c.endpoints.is_empty()
                    && now.saturating_duration_since(c.last_association) < Duration::from_millis(80)
                    && let Some(p) = self.r.peers.get(&id)
                    && let Some(retry) = p.rejoin
                    && now < retry.until
                    && retry.remaining > 0
                    && p.setup
                    && p.polls <= 1
                    && p.no_setup_data()
                    && p.delivery == ControllerDelivery::HostManaged
                    && self.xbox_one_recovery(peer)
                {
                    self.r.rejoins.insert(peer, retry);
                }
            }
            let resync = matches!(event, Event::Disassociate(..))
                && self
                    .start_resync(peer, now, pairing::ResyncTrigger::LinkLost)
                    .is_some();
            // A protected frame can still be stale, malformed or a duplicate.
            // Sample only a single primary report after actual input delivery.
            let sample = if self.r.io.policy().wake_recovery
                && let Event::Gip(id, _, true, data, _, _) = &event
                && let Some(station) = self.r.peers.get(id)
                && (station.learning || station.route.enabled)
                && let Some(client) = self.clients.0.get(id)
                && let Some(seq) = peer::sample_sequence(data, client)
            {
                Some((*id, seq, station.last_seen, client.rx_stats.report_count()))
            } else {
                None
            };
            self.handle(Some(event), now)?;
            if power_on
                && self.xbox_one_recovery(peer)
                && let Some(id) = self.clients.existing_slot(peer)
                && self.clients.0[&id].last_association == now
                && let Some(p) = self.r.peers.get_mut(&id)
            {
                p.rejoin = Some(Rejoin {
                    until: now + Duration::from_secs(4),
                    remaining: 2,
                });
            }
            if let Some((id, seq, previous, count)) = sample
                && let Some(client) = self.clients.0.get(&id)
                && client.rx_stats.report_count() > count
                && let Some(station) = self.r.peers.get_mut(&id)
            {
                station.observe_input(id, now, previous, seq);
            }
            if resync && self.pair.candidate == Some(peer) {
                self.prepare_pairing_retry(peer, now)?;
            }
            // Stop advertising on association. Recovery for two missed
            // replies requires a separate pre-Hello check.
            if invited && self.clients.existing_slot(peer).is_some() {
                self.pairing_associated(now)?;
            }
            let multiple = self.r.peers.len() > 1;
            if let Some(id) = self.r.response_window.take()
                && let Some(station) = self.r.peers.get_mut(&id)
            {
                // Only the current sender's packet can still be useful. An
                // ignored response leaves its pending retry intact.
                let endpoint = self.clients.0.get(&id).and_then(|c| c.endpoints.get(&0));
                station.terminator = endpoint.and_then(|ep| ep.rx.awaiting_terminator());
                let current = endpoint
                    .and_then(|ep| ep.tx.as_ref())
                    .and_then(crate::gip::Reliable::pending_packet);
                station.pending.get_mut().retain(|cmd| {
                    cmd.security_fragment()
                        .is_none_or(|fragment| Some(fragment) == current)
                });
                station.respond(&self.r.io, now, multiple, self.r.split)?;
            }
        }
        Ok(())
    }

    // The basic rate belongs to the whole Xbox AP. Pairing still uses
    // 6 Mb/s. A saved controller joining must not slow an established
    // headset's full-size packets for the duration of its setup.
    fn playback_rate_active(&self) -> bool {
        let joining = self.r.peers.values().any(|peer| peer.setup);
        self.r.io.policy().fixed_stereo[pairing::band(self.r.channel())]
            && self.pair.opened_at.is_none()
            && self.pair.candidate.is_none()
            && self.clients.0.iter().any(|(id, client)| {
                client.connected()
                    && self.r.peers.get(id).is_some_and(|peer| !peer.setup)
                    && client.endpoints.values().any(|ep| {
                        ep.audio
                            .as_ref()
                            .is_some_and(|audio| audio.use_playback_rate(joining))
                    })
            })
    }

    // Changing the Xbox AP's basic rate affects every playback packet.
    // Require just one playing endpoint and no competing setup exchanges.
    fn playback_settings(&mut self, now: Instant, balanced: bool) -> PlaybackSettings {
        let Some(current) = self.r.io.adjustable_rate() else {
            return PlaybackSettings::default();
        };
        let policy = self.r.io.policy();
        let one_peer = self.r.peers.len() == 1;
        let allow_lower = policy.stereo_18_5ghz && one_peer;
        if !(allow_lower || policy.stereo_36_5ghz)
            || pairing::band(self.r.channel()) != 1
            || !self.can_time_playback()
            || self.r.peers.values().any(|p| p.setup)
        {
            return PlaybackSettings::default();
        }
        let mut streams = self.clients.0.iter().flat_map(|(id, c)| {
            c.endpoints.iter().filter_map(move |(index, ep)| {
                let audio = ep.audio.as_ref()?;
                audio.render_deadline()?;
                Some((id, c, index, audio))
            })
        });
        let Some((id, client, index, audio)) = streams.next() else {
            return PlaybackSettings::default();
        };
        if streams.next().is_none()
            && client.connected()
            && audio.stereo_playback()
            && let Some(peer) = self.r.peers.get_mut(id)
            && peer.stereo_endpoint() == Some(*index)
        {
            let signal = policy
                .stereo_36_5ghz
                .then(|| client.rx_stats.recent_dbm(now, crate::audio::INTERVAL * 9))
                .flatten();
            let solo = policy.stereo_txq_5ghz
                && self.r.shared
                && !self.r.split
                && one_peer
                && peer.delivery == ControllerDelivery::HostManaged;
            let queue = if !solo {
                PlaybackQueue::Standard
            } else if balanced {
                PlaybackQueue::Balanced
            } else {
                PlaybackQueue::Shared
            };
            return PlaybackSettings {
                rate: peer.playback_rate(now, current, allow_lower, signal, queue),
                voice: solo.then(|| peer.audio.get()),
            };
        }
        PlaybackSettings::default()
    }

    // Generic cards compare host timing. An adjustable split-channel
    // preset only measures the other pad for rate recovery. Never mix the
    // two experiments or infer support from two channel numbers alone.
    fn can_compare_stereo(&self, now: Instant) -> bool {
        let policy = self.r.io.policy();
        let split = self.r.split && self.r.shared && policy.split_stereo;
        let timing = policy.adapt.timing
            && !policy.fixed_stereo.contains(&true)
            && !self.r.io.fast_playback()
            && (!self.r.split || split);
        let rate = split
            && self.r.peers.len() == 2
            && policy.stereo_36_5ghz
            && pairing::band(self.r.channel()) == 1
            && self.r.io.adjustable_rate().is_some();
        if !(timing || rate)
            || self.r.wake_timing != recovery::Mode::Automatic
            || !self
                .r
                .peers
                .values()
                .any(|p| p.tracking_stereo_input() || p.assisting_stereo(now))
            || self.clients.0.len() != self.r.peers.len()
        {
            return false;
        }
        let mut playing = false;
        for (&id, p) in &self.r.peers {
            let Some(c) = self.clients.0.get(&id) else {
                return false;
            };
            if c.mac != p.mac
                || p.delivery != ControllerDelivery::HostManaged
                || !c.gamepad_ready()
                || !c.primary_gamepad()
                || c.retirement().is_some()
                || !self.bonds.paired().contains_key(&p.mac)
            {
                return false;
            }
            for ep in c.endpoints.values() {
                if let Some(audio) = &ep.audio
                    && audio.render_deadline().is_some()
                {
                    if playing || !audio.stereo_playback() {
                        return false;
                    }
                    playing = true;
                }
            }
        }
        playing
    }

    fn service_playback(&mut self, now: Instant) -> io::Result<Option<Instant>> {
        if !self.r.io.policy().observe_stereo() {
            return Ok(None);
        }
        let mut next: Option<Instant> = None;
        let multiple = self.r.peers.len() > 1;
        let enabled = self.can_time_playback();
        let joining = multiple && self.r.peers.values().any(|peer| peer.setup);
        let compare = enabled && multiple && !joining && self.can_compare_stereo(now);
        let mut speaker = None;
        for (&id, peer) in &mut self.r.peers {
            let Some(index) = peer.stereo_endpoint() else {
                continue;
            };
            // Without a reply station there is no routing pass to
            // tell the stream about a competing setup exchange.
            if !self.r.stations.replies.supported {
                peer.setup_contention = enabled && joining && peer.assisting_stereo(now);
            }
            if enabled
                && self
                    .clients
                    .0
                    .get(&id)
                    .and_then(|c| c.endpoints.get(&index))
                    .and_then(|ep| ep.audio.as_ref())
                    .is_some_and(crate::audio::Audio::stereo_playback)
            {
                if peer.delivery == ControllerDelivery::HostManaged
                    && (self.r.io.fast_playback() || peer.assisting_stereo(now))
                {
                    speaker = Some(id);
                }
                peer.compare_stereo(now, id, compare.then_some(&self.clients));
                // A join can start while a one-shot deadline is pending,
                // even on cards with no station worker to flag contention.
                // Only established recovery can share the setup windows.
                if joining && !peer.assisting_stereo(now) {
                    continue;
                }
                if let Some(due) = peer.service_stereo(&self.r.io, now, multiple)? {
                    next = Some(next.map_or(due, |at| at.min(due)));
                }
            } else {
                peer.reset_stereo();
            }
        }
        // A monitored split or a card without a direct station can also
        // combine redundant motor writes. Neither needs a station change.
        let pair = self.r.peers.len() == 2
            && !joining
            && self.r.wake_timing == recovery::Mode::Automatic
            && (!self.r.split || self.r.shared);
        for (&id, peer) in &mut self.r.peers {
            peer.share_rumble(
                pair && speaker.is_some_and(|other| other != id)
                    && peer.delivery == ControllerDelivery::HostManaged
                    && self.clients.0.get(&id).is_some_and(|c| {
                        c.mac == peer.mac
                            && c.input_ready()
                            && c.retirement().is_none()
                            && c.reply_access() == reply_station::Access::Alone
                            && c.endpoints
                                .get(&0)
                                .and_then(|ep| ep.identity)
                                .is_some_and(|i| (i.vendor(), i.product()) == (0x045e, 0x02d1))
                    }),
            );
        }
        Ok(next)
    }

    fn can_recover_replies(&self) -> bool {
        !self.r.split
            && self.can_time_playback()
            && (self.r.peers.len() == 1 || self.r.stations.replies.supported)
    }

    // Stereo feedback does not need a direct station for empty replies.
    fn can_time_playback(&self) -> bool {
        self.r.io.policy().wake_recovery
            && self.r.wake_timing != recovery::Mode::Fixed
            && !self.r.stopping
            && !self.r.diagnostic
            && !self.r.calibrate
            && (!self.r.split || self.r.io.policy().split_stereo)
            && self.pair.opened_at.is_none()
            && self.pair.candidate.is_none()
    }

    // Signal a loss of established input to the shared-radio guard only
    // when reception times out. Failed setup and local teardown are unrelated.
    fn expire_wifi(&mut self, now: Instant) -> io::Result<bool> {
        self.expire_power_offs(now)?;
        self.expire_pairing_delivery(now)?;
        // Idle pads still exchange QoS polls. Only fresh authenticated data
        // or a poll can extend the lifetime of an encrypted link.
        let mut timed_out = false;
        let mut still_connected = false;
        let competing = self.r.shared && self.r.peers.len() > 1;
        let recover = self.can_recover_replies();
        let direct_only = recover && self.r.peers.len() > 1;
        let channel = recover.then(|| self.r.channel());
        self.r.setup_retry.retain(|_, retry| now < retry.until);
        self.r.rejoins.retain(|_, retry| now < retry.until);
        for slot in 1..=super::MAX_SLOTS {
            let (Some(peer), Some(client)) =
                (self.r.peers.get_mut(&slot), self.clients.0.get_mut(&slot))
            else {
                continue;
            };
            if peer.setup_recovery && !recover {
                peer.stop_recovery(slot, now);
                self.r.setup_retry.remove(&peer.mac);
            }
            let failed = peer.failed_accessories.take();
            if failed != 0 {
                for index in 1..=7 {
                    if failed & (1 << index) != 0 {
                        eprintln!(
                            "Slot {slot}.{index}: accessory output stalled or refused, waiting for a new Hello"
                        );
                        client.endpoints.insert(
                            index,
                            super::Endpoint {
                                detached: true,
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            if let Some(reason) = peer.tx_failure.get() {
                diagnose::transmit_failed();
                self.link_lost(slot, reason)?;
            } else if matches!(client.link, super::Link::Open { .. })
                && client.endpoints.is_empty()
                && now.saturating_duration_since(peer.last_seen) >= Duration::from_secs(4)
            {
                // Before Hello there is no metadata or handshake timer.
                // A silent association would block discovery for a minute.
                let mac = peer.mac;
                if peer.tx == Some(adaptive::Tx::Uapsd) && peer.polls == 0 && peer.no_setup_data() {
                    let channel = self.r.channel();
                    if let Some(adaptive) = &mut self.r.adaptive {
                        adaptive.silent_uapsd(mac, channel);
                    }
                }
                let reason = self
                    .r
                    .discovery_status(slot)
                    .map_or("Wi-Fi controller silent before Hello", |s| s.before_hello);
                self.r.disassociate(mac)?;
                let resync = self
                    .start_resync(mac, now, pairing::ResyncTrigger::LinkLost)
                    .is_some();
                diagnose::silent();
                self.remove(slot, reason)?;
                if resync && self.pair.candidate == Some(mac) {
                    self.prepare_pairing_retry(mac, now)?;
                }
            } else if client.link == super::Link::Encrypted
                && now.saturating_duration_since(peer.last_seen) >= Duration::from_secs(2)
            {
                timed_out |= client.connected() && client.retirement().is_none();
                // The first setup attempt after losing established input
                // can stall before confirmation. Preserve the symptom
                // and single-attempt reply policy, never the old clock.
                if let Some(channel) = channel
                    && (peer.learning || peer.route.enabled)
                    && client.input_ready()
                    && client.retirement().is_none()
                    && self.bonds.paired().contains_key(&peer.mac)
                {
                    self.r.setup_retry.insert(
                        peer.mac,
                        SetupRetry {
                            channel,
                            until: now + Duration::from_secs(30),
                            late: peer.recovery.late_replies() && !peer.route.failed,
                        },
                    );
                }
                diagnose::unresponsive();
                self.signal_lost(
                    slot,
                    "Wi-Fi timeout after 2 s without an accepted poll or fresh protected data",
                    now,
                )?;
            } else if client.connected() {
                still_connected = true;
                if peer.setup {
                    peer.finish_setup(true);
                    self.r.setup_retry.remove(&peer.mac);
                }
                peer.setup = false;
                // Association already cancelled single-player predictions.
                // Stopping them again here would also erase the controller's
                // one-use late-reply evidence before the first route check.
                if self.r.io.policy().wake_recovery && !direct_only {
                    let gamepad = client.endpoints.get(&0).and_then(|ep| ep.pad.as_ref());
                    let solo = client.endpoints.len() == 1
                        || (self.r.stations.replies.supported
                            && client.reply_access() == reply_station::Access::Alone);
                    peer.update_recovery(
                        slot,
                        now,
                        recover
                            && solo
                            && gamepad.is_some_and(|pad| {
                                pad.profile.layout == crate::metadata::Layout::Gamepad
                            }),
                    );
                }
                if !peer.every_wake() {
                    peer.next_empty.get_or_insert(now);
                }
                client.rx_stats.sample_wifi(now, peer.audio.get());
            } else if peer.delivery == ControllerDelivery::HostManaged {
                let retrying = client.setup_retrying(now);
                let confirming = matches!(client.link, super::Link::KeyInstalled { .. });
                // A missing initial Identify response precedes the
                // protected setup retry timers. The request itself must
                // have retried, with the saved controller still polling.
                let identify_retry = matches!(client.link, super::Link::Open { .. })
                    && client.endpoints.get(&0).is_some_and(|ep| {
                        !ep.protected
                            && ep
                                .request
                                .as_ref()
                                .is_some_and(crate::gip::RequestTimer::retrying)
                    });
                // With consistently late empty completions we can align
                // before the first confirmation timeout. Otherwise still
                // require a real retry. Only optional replies can move.
                let late = self.r.stations.replies.supported
                    && peer.recovery.late_replies()
                    && client.endpoints.len() == 1
                    && client.primary_gamepad();
                if let Some(channel) = channel
                    && !peer.setup_recovery
                    && (late || peer.polls >= 32)
                    && now.saturating_duration_since(peer.last_seen) < Duration::from_millis(100)
                    && (late
                        || identify_retry
                        || (confirming && (retrying || peer.recovery.late_replies()))
                        || client
                            .endpoints
                            .get(&0)
                            .is_some_and(|ep| ep.authentication_retrying(now)))
                    && self.bonds.paired().contains_key(&peer.mac)
                {
                    peer.setup_recovery = true;
                    if retrying || identify_retry {
                        peer.recovery.retried_setup();
                    }
                    peer.next_empty = None;
                    self.r.setup_retry.insert(
                        peer.mac,
                        SetupRetry {
                            channel,
                            until: now + Duration::from_secs(30),
                            late: peer.recovery.late_replies() && !peer.route.failed,
                        },
                    );
                    session_info!(
                        "Slot {slot} · Adaptive timing · single-attempt empty replies during setup · {}",
                        if identify_retry {
                            "initial metadata retry"
                        } else if retrying {
                            "retry"
                        } else {
                            "late TX completions"
                        }
                    );
                }
                if peer.series_default
                    || peer.setup_recovery
                    || peer.next_empty.is_some()
                    || !(retrying || (competing && peer.start_sent))
                {
                    continue;
                }
                // A delayed setup can compete with this pad's own empty
                // replies, even with only one controller. Keep the setup
                // rate and every command window until input is ready.
                peer.next_empty = Some(now);
                if !competing {
                    session_info!("Slot {slot}.0: spacing empty Wi-Fi replies during setup retry");
                }
            }
        }
        Ok(timed_out && !still_connected)
    }
}

impl Session<'_, Wifi<socket::Socket>> {
    fn listen(
        &mut self,
        stop: &AtomicBool,
        guard: &interface::Guard,
        mut control: Option<&mut control_socket::Server>,
        status: &mut status::Server,
        mut observe: impl FnMut(&mut Self, Instant) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut maintenance = super::Maintenance::start(&self.bonds, None)?;
        let mut next_power = Instant::now();
        let mut next_playback: Option<Instant> = None;
        let mut voice = voice::Queue::default();
        let mut data = [0; 4096];
        while !stop.load(Ordering::Relaxed) && !guard.ended() {
            let now = Instant::now();
            if guard.button.swap(false, Ordering::Relaxed) {
                self.handle(Some(Event::Button), now)?;
            }
            let maintenance_due = now >= next_power;
            let prioritize_input = maintenance_due && self.r.io.policy().prioritize_input;
            if maintenance_due {
                if Path::new(power::SLEEP).is_dir() {
                    self.prepare_sleep()?;
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !stop.load(Ordering::Relaxed)
                        && !guard.ended()
                        && Instant::now() < deadline
                        && self.r.peers.values().any(Peer::shutdown_pending)
                    {
                        if let Some(n) = self.r.io.read(&mut data, power::POLL)? {
                            self.sleep_packet(&mut data[..n], Instant::now())?;
                        }
                    }
                    return Ok(());
                }
                if self.expire_wifi(now)? {
                    guard.controller_timeout.store(true, Ordering::Relaxed);
                }
                if observe(self, now)? {
                    return Ok(());
                }
                if !prioritize_input {
                    maintenance.update(self, now, None)?;
                }
                self.confirm_channel(guard);
                self.audio_maintenance(guard, now)?;
                next_power = now + power::POLL;
            }
            // Give one already queued packet its wake window before
            // sampling link health and scheduling the periodic checks.
            // Never wait for traffic when that work is due.
            let mut timeout = if prioritize_input {
                Duration::ZERO
            } else {
                let timeout = self.poll_timeout(now);
                if self.r.stations.installing() {
                    timeout.min(Duration::from_millis(1))
                } else {
                    timeout
                }
            };
            if self.r.stations.replies.supported && !self.r.stopping {
                timeout = self.update_reply_station(Instant::now(), timeout)?;
            }
            let mut precise = false;
            if self.r.io.policy().wake_recovery && !self.r.stopping {
                let now = Instant::now();
                for peer in self.r.peers.values_mut() {
                    let next = peer.wake_timeout(&self.r.io, now, timeout)?;
                    if next < timeout {
                        precise = peer.precise_wake();
                        timeout = next;
                    }
                }
            }
            // A confirmed packet can finish just before the next stereo
            // slot. Recheck then, even if the radio stays quiet. As usual
            // any incoming controller frame gets the first turn.
            if let Some(due) = next_playback {
                let wait = due.saturating_duration_since(Instant::now());
                if wait < timeout {
                    timeout = wait;
                    precise = true;
                }
            }
            let (waited, input) = self.r.io.read_input(&mut data, timeout, precise)?;
            let dispatch = Instant::now();
            match input {
                Some(socket::Input::Monitor(n)) => {
                    self.wifi_packet(&mut data[..n], dispatch)?;
                    self.r.io.finish_input();
                }
                Some(socket::Input::Status(report)) => self.wifi_status(report, dispatch)?,
                None => (),
            }
            if prioritize_input {
                maintenance.update(self, Instant::now(), None)?;
            }
            maintenance.poll(&mut self.bonds)?;
            self.tick()?;
            self.service(control.as_deref_mut(), Some(status), Instant::now())?;
            let playback = self
                .playback_rate_active()
                .then(|| self.playback_settings(Instant::now(), voice.balanced()));
            voice.update(playback.as_ref().and_then(|p| p.voice), |balanced| {
                self.r.io.interfaces.stereo_queue(balanced)
            });
            // The comparison can revert the queue on this very report.
            self.r.io.set_stereo(playback.map(|p| match p.rate {
                PlaybackRate::Highest if !voice.balanced() => PlaybackRate::Normal,
                rate => rate,
            }));
            next_playback = self.service_playback(Instant::now())?;
            // Process disconnects, expired invitations and control commands
            // before admitting a peer whose station ACK just arrived.
            if self.r.stations.installing() && !stop.load(Ordering::Relaxed) && !guard.ended() {
                self.complete_install(Instant::now())?;
            }
            let timing = self.input_timing.get_or_insert_default();
            timing.max_queue_us = self.r.io.max_queue_us();
            timing.max_work_us = timing
                .max_work_us
                .max(now.elapsed().saturating_sub(waited).as_micros() as u64);
        }
        Ok(())
    }
}
