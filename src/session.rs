// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One event loop owns the radio and all wireless client IDs (WCIDs).
// In the guided Wi-Fi test the structured recorder already captures
// these milestones. Keep warnings and requests for user action visible.
macro_rules! session_info {
    ($($arg:tt)*) => {
        if !crate::session::wifi::diagnose::guiding() {
            println!($($arg)*);
        }
    };
}

mod approval;
mod channels;
mod check;
mod extensions;
use check::GamepadAction;
mod diagnostics;
pub(crate) mod gamepads;
mod snapshot;
mod worker;
pub(crate) use snapshot::{
    Controller, ControllerList, Headset, PairedDevice, PairedState, PendingApproval,
};
pub(crate) mod wifi;
use crate::{
    bonds::{Bond, Bonds},
    control_socket,
    controls::Controls,
    device_name,
    gamepad::{AuxiliaryInput, Pad, RUMBLE_TICK_MS, stop_rumble},
    gip::{self, Frame, Identity, ReceiveTick, RequestTimer, Retry, SYSTEM},
    metadata,
    radio::{Radio, Wireless},
    security::{Exchange, LinkKey, Reply},
    status::{PaddleInput, PairingFeedback, RetryAction, UNCERTIFIED_DEVICE},
    trigger_test::TriggerTest,
    usb::{InputEndpoint, Transfers},
    wire::{self, Event, Mac},
};
use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, Write},
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReconnectChannel {
    Confirmed,
    AudioTrial,
    AudioRetry,
    AudioSearch(usize),
    Candidate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetryBeacon {
    until: Instant,
    // A short discovery beacon alone needs no action from the user.
    action: Option<RetryAction>,
}

struct Pairing {
    opened_at: Option<Instant>,
    // The Wi-Fi beacon can briefly advertise a retry to the selected
    // candidate. Only opened_at can grant a new invitation.
    retry_beacon: Option<RetryBeacon>,
    until: Instant,
    next_scan: Option<Instant>,
    // An answered probe on a shortened first stop gets the same
    // discovery time as on the original audio trial.
    first_probe_until: Option<Instant>,
    reconnecting: bool,
    candidate: Option<Mac>,
    last_paired: Option<Mac>,
    feedback: Option<PairingFeedback>,
    waiter: Option<UnixStream>,
}
impl Pairing {
    // Allow ten seconds to turn on a pad and five for discovery before
    // interrupting the beacon to change the receiver's channel.
    const FIRST_DWELL: Duration = Duration::from_secs(15);

    // Scan for bonded controllers on startup and resume without advertising pairing.
    fn new(now: Instant) -> Self {
        Self {
            opened_at: None,
            retry_beacon: None,
            candidate: None,
            last_paired: None,
            feedback: None,
            waiter: None,
            until: now + Duration::from_secs(60),
            next_scan: Some(now + Duration::from_secs(2)),
            first_probe_until: None,
            reconnecting: false,
        }
    }
    fn reconnect_scan(&mut self, now: Instant, first: ReconnectChannel) {
        let short = Duration::from_secs(5);
        let dwell = match first {
            ReconnectChannel::Confirmed | ReconnectChannel::AudioTrial => Self::FIRST_DWELL,
            ReconnectChannel::Candidate | ReconnectChannel::AudioRetry => short,
            // Share the short wait across clear channels. Each later
            // beacon already gets one full second through scan_complete.
            ReconnectChannel::AudioSearch(others) => {
                short - Duration::from_secs(others.min(4) as u64)
            }
        };
        self.first_probe_until = matches!(
            first,
            ReconnectChannel::AudioRetry | ReconnectChannel::AudioSearch(_)
        )
        .then_some(now + Self::FIRST_DWELL);
        self.reconnecting = true;
        self.until = now + Duration::from_secs(60);
        self.next_scan = Some(now + dwell);
    }
    fn scan_complete(&mut self, now: Instant) {
        // Restarting the Linux AP can take longer than an entire stop.
        // Count the listening window only once the new beacon is live.
        if self.reconnecting {
            self.first_probe_until = None;
            self.next_scan = Some(now + Duration::from_secs(1));
        } else if self.opened_at.is_some() {
            self.activity(now);
        }
    }
    fn start(&mut self, now: Instant) -> bool {
        if self.opened_at.is_some() {
            if now < self.until {
                return false;
            }
            self.finish(PairingFeedback::TimedOut);
        }
        self.next_scan = Some(now + Self::FIRST_DWELL);
        self.first_probe_until = None;
        self.reconnecting = false;
        self.last_paired = None;
        self.feedback = None;
        self.opened_at = Some(now);
        self.until = now + Duration::from_secs(60);
        true
    }
    fn verify(&mut self, mac: Mac, until: Instant) {
        self.close();
        self.until = until;
        self.candidate = Some(mac);
        self.feedback = Some(PairingFeedback::Verifying);
    }

    fn finish(&mut self, result: PairingFeedback) {
        wifi::diagnose::pairing_finished(&result);
        session_info!("{result}");
        if let Some(peer) = self.waiter.take() {
            let reply = match result {
                PairingFeedback::Paired { .. } => Ok(result.to_string()),
                _ => Err(io::Error::other(result.to_string())),
            };
            control_socket::reply(peer, reply);
        }
        self.last_paired = self
            .candidate
            .take()
            .filter(|_| matches!(result, PairingFeedback::Paired { .. }));
        self.feedback = Some(result);
    }
    fn accepts(&self, now: Instant) -> bool {
        self.opened_at.is_some_and(|start| start <= now) && now < self.until
    }

    fn retry(&self, now: Instant) -> Option<(RetryAction, u64)> {
        let retry = self.retry_beacon.filter(|b| now < b.until)?;
        let left = retry.until.duration_since(now);
        Some((
            retry.action?,
            left.as_secs() + u64::from(left.subsec_nanos() != 0),
        ))
    }

    fn restart_seconds(&self, now: Instant) -> Option<u64> {
        self.retry(now)
            .and_then(|(action, seconds)| (action == RetryAction::Restart).then_some(seconds))
    }

    fn resync_seconds(&self, now: Instant) -> Option<u64> {
        self.retry(now)
            .and_then(|(action, seconds)| (action == RetryAction::Resync).then_some(seconds))
    }

    fn progress(&mut self, message: &str) {
        session_info!("{message}");
        if let Some(peer) = &mut self.waiter {
            let _ = writeln!(peer, "INFO {message}");
        }
    }

    fn close(&mut self) {
        self.opened_at = None;
        self.retry_beacon = None;
        self.next_scan = None;
        self.first_probe_until = None;
        self.reconnecting = false;
    }
    fn activity(&mut self, now: Instant) {
        if let Some(deadline) = &mut self.next_scan {
            *deadline = (*deadline).max(now + Duration::from_secs(2));
            if let Some(until) = self.first_probe_until.take() {
                *deadline = (*deadline).max(until);
            }
        }
    }
    fn led(&self, clients: usize) -> u8 {
        if self.opened_at.is_some() {
            0
        } else if clients > 0 {
            1
        } else {
            2
        }
    }
    fn tick(&mut self, now: Instant, clients: &Clients) -> Tick {
        if now >= self.until {
            if self.candidate.is_some() {
                return Tick::VerificationExpired;
            }
            if self.opened_at.is_some() {
                self.finish(PairingFeedback::TimedOut);
            }
        }
        let Some(next_scan) = self.next_scan else {
            return Tick::Idle;
        };
        let idle = clients.0.is_empty();
        if now >= self.until {
            // Close advertising on time. If setup is still in progress,
            // keep the expired deadline so a failed attempt restores the
            // preferred channel as soon as the receiver becomes idle.
            let was_open = self.opened_at.take().is_some();
            if idle || clients.0.values().any(Client::connected) {
                self.close();
            }
            return if was_open || idle {
                Tick::Close
            } else {
                Tick::Idle
            };
        }
        if idle && now >= next_scan {
            self.activity(now);
            return Tick::Scan;
        }
        Tick::Idle
    }
}
#[derive(PartialEq, Debug)]
enum Tick {
    Close,
    VerificationExpired,
    Scan,
    Idle,
}
/// The WCID identifies a radio peer. The expansion index inside each GIP
/// packet identifies the primary device or one of its hot-pluggable functions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Open {
        deadline: Instant,
    },
    KeyInstalled {
        sequence: u8,
        next_retry: Instant,
        deadline: Instant,
    },
    Encrypted,
}

enum Confirmation {
    Wait,
    Repeat(u8),
    Expired,
}

impl Link {
    const CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
    const CONFIRM_RETRY: Duration = Duration::from_secs(1);

    fn open(now: Instant) -> Self {
        // Bound even silent associations and repeated announcements. Each
        // individual exchange still has its own shorter retry deadline.
        Self::Open {
            deadline: now + Duration::from_secs(60),
        }
    }

    fn key_installed(sequence: u8, now: Instant) -> Self {
        Self::KeyInstalled {
            sequence,
            next_retry: now + Self::CONFIRM_RETRY,
            deadline: now + Self::CONFIRM_TIMEOUT,
        }
    }

    fn accepts_confirmation(self, now: Instant) -> bool {
        match self {
            Self::KeyInstalled { deadline, .. } => now < deadline,
            Self::Encrypted => true, // the controller may have missed our reply
            Self::Open { .. } => false,
        }
    }

    fn poll_confirmation(&mut self, now: Instant) -> Confirmation {
        match self {
            Self::KeyInstalled { deadline, .. } if now >= *deadline => Confirmation::Expired,
            Self::KeyInstalled {
                sequence,
                next_retry,
                ..
            } if now >= *next_retry => {
                *next_retry = now + Self::CONFIRM_RETRY;
                Confirmation::Repeat(*sequence)
            }
            _ => Confirmation::Wait,
        }
    }
}

// The original Xbox One controller can retain its receive high-water
// mark when only the adapter loses power. Start above earlier traffic
// even across driver restarts. Fresh authenticated keys, not the clock,
// provide nonce separation between sessions.
fn initial_pn(bond: Bond, now: SystemTime) -> io::Result<u64> {
    if (bond.vendor, bond.product, bond.version) != (0x045e, 0x02d1, 1) {
        return Ok(1);
    }
    let elapsed = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(io::Error::other)?;
    // Eight thousand numbers per second leaves room for commands and audio.
    let start = elapsed.as_millis() * 8 + 1;
    if start >= 1u128 << 47 {
        return Err(io::Error::other(
            "clock outside controller packet number range",
        ));
    }
    Ok(start as u64)
}

fn security_complete(index: u8, sequence: u8) -> Vec<u8> {
    gip::packet(6, SYSTEM | index, sequence, &[1, 0])
}

struct Client {
    associated: Instant,
    last_association: Instant,
    rx_stats: diagnostics::Reception,
    history: diagnostics::History,
    link: Link,
    mac: Mac,
    endpoints: BTreeMap<u8, Endpoint>,
    counters: Option<[u64; 16]>,
    // A first-use key may only finish protected discovery until approved.
    enrolling: Option<Bond>,
    approval: Option<approval::Prompt>,
    chatpad: Option<bool>,
    // One idle timer covers all endpoints on this wireless link. OFF
    // disables refreshes while we wait for the device to disconnect.
    next_full_power: Option<Instant>,
}

const FULL_POWER_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retirement {
    Reset,
    InactiveStatus,
    OpenTimeout,
    SecurityTimeout,
    SecurityFailed,
    ActiveStatus,
    FirstInput,
    Configuration,
    Capabilities,
    RejectedCapabilities(&'static str),
    Metadata,
    RejectedMetadata(&'static str),
    InputFailed,
}

impl Retirement {
    fn message(self, protected: bool) -> &'static str {
        match self {
            Self::Reset => "controller session reset",
            Self::InactiveStatus => "controller reported inactive status",
            Self::OpenTimeout => "controller authentication timed out",
            Self::SecurityTimeout => "security exchange timed out",
            Self::SecurityFailed => "security exchange failed",
            Self::ActiveStatus => "timed out awaiting active status before authentication",
            Self::FirstInput => "timed out waiting for first gamepad input",
            Self::Configuration => "class configuration timed out",
            Self::Capabilities => "timed out waiting for protected gamepad capabilities",
            Self::RejectedCapabilities(message) => message,
            Self::Metadata if protected => "timed out waiting for protected metadata",
            Self::Metadata => "timed out waiting for initial metadata",
            Self::RejectedMetadata(reason) => reason,
            Self::InputFailed => "Linux input device failed",
        }
    }
}

#[derive(Default, PartialEq)]
enum IdleIdentify {
    #[default]
    Disabled,
    AwaitingPoll,
    Ready,
}

#[derive(Default)]
struct Endpoint {
    retirement: Option<Retirement>,
    rebuilt_input: bool,
    name: String,
    // uinput fixes the name when the device is created. Keep the name
    // used by this connection until the next authenticated reconnect.
    input_nickname: Option<String>,
    rx: gip::Receiver,
    identity: Option<Identity>,
    request: Option<RequestTimer>,
    idle_identify: IdleIdentify,
    metadata_error: Option<metadata::Error>,
    capabilities_error: Option<&'static str>,
    extended: extensions::Extended,
    messages: metadata::Messages,
    vendor: extensions::Vendor,
    // Layout accepted for this endpoint's current discovery round.
    gamepad_layout: bool,
    // Inactive accessory slots can still receive trailing capture frames.
    // Only a new Hello starts another discovery and clears this marker.
    detached: bool,
    // A validated primary gamepad layout can cross the cipher switch.
    // Keep the expected shape until the first real main report, even
    // when protected active status has already confirmed START.
    pending_gamepad: Option<metadata::Profile>,
    // Authenticated control changes between START and binding the pad.
    startup_inputs: VecDeque<AuxiliaryInput>,
    security: Option<Exchange>,
    auth_version: Option<u8>,
    // A complete protected Active status can precede input on a quiet pad.
    start_request: Option<RequestTimer>,
    security_sequence: u8,
    // Only messages that advanced this exchange (at most nine). The
    // controller's ACKs have identical bodies, even across different stages.
    security_rx: Vec<u8>,
    key: Option<(LinkKey, u8, Bond)>,
    tx: Option<gip::Reliable>,
    paddle_input: Option<PaddleInput>,
    auth_deadline: Option<Instant>,
    system_sequence: u8,
    extended_sequence: u8,
    vendor_sequences: BTreeMap<u8, u8>,
    motor_sequence: Option<Arc<AtomicU8>>,
    audio: Option<crate::audio::Audio>,
    audio_sequence: u8,
    control: Option<control_socket::Server>,
    lights: Option<crate::accessory::Lights>,
    wheel: Option<crate::accessory::WheelInfo>,
    arcade: Option<crate::accessory::ArcadeButtons>,
    hid: Option<crate::hid::Hid>,
    recent: VecDeque<[u8; 32]>,
    protected: bool,
    defer_activation: bool,
    held: Option<(metadata::Profile, Vec<u8>)>,
    is_chatpad: bool,
    config: Option<(metadata::Profile, RequestTimer)>,
    #[cfg(test)]
    record_input: bool,
    #[cfg(test)]
    recorded_hid: Option<std::os::unix::net::UnixDatagram>,
    pad: Option<Pad>,
    returning: Option<Box<PausedPad>>,
    reserved_until: Option<Instant>,
    input_seen: bool,
    battery: crate::battery::Battery,
    next_rumble: Option<Instant>,
    check: Option<check::ControllerCheck>,
}

const ENABLE_PADDLES: u8 = 0x4d;

struct Route<'a> {
    transmit: &'a dyn Fn(&[u8], gip::Delivery) -> io::Result<()>,
    id: u8,
    index: u8,
}

impl Route<'_> {
    fn start_reliable(
        &self,
        command: u8,
        flags: u8,
        sequence: u8,
        data: Vec<u8>,
    ) -> io::Result<gip::Reliable> {
        let mut tx =
            gip::Reliable::start(command, flags | self.index, sequence, data, Instant::now())?;
        self.send_reliable(&tx)?;
        // A synchronous USB write can consume the entire GIP retry window.
        tx.initial_write_completed(Instant::now());
        Ok(tx)
    }

    fn send_reliable(&self, tx: &gip::Reliable) -> io::Result<()> {
        // Only the optional paddle request can wait for the next GIP retry
        // after a transient write failure. Disconnects and auth errors propagate.
        match (self.transmit)(tx.packet(), gip::Delivery::Ordinary) {
            Err(e)
                if tx.command() == ENABLE_PADDLES
                    && matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                    ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    fn address(&self) -> String {
        control_socket::id(self.id, self.index)
    }
    fn label(&self, name: &str) -> String {
        device_name::label(self.id, self.index, name)
    }
}

impl Client {
    // Keep OFF and its trailing STOPs in one wake, including when the
    // association will be removed immediately after the write.
    fn power_off(&mut self) -> Option<Vec<u8>> {
        let mut packet = self.endpoints.get_mut(&0)?.packet(0, 5, SYSTEM, &[4]);
        for (&index, ep) in &mut self.endpoints {
            if index == 0 || (ep.identity.is_some() && !ep.detached && ep.held.is_none()) {
                packet.extend(ep.packet(index, 5, SYSTEM, &[1]));
            }
        }
        Some(packet)
    }

    fn new(mac: Mac, link: Link) -> Self {
        let now = Instant::now();
        Self {
            associated: now,
            last_association: now,
            rx_stats: Default::default(),
            history: Default::default(),
            mac,
            link,
            endpoints: BTreeMap::new(),
            counters: None,
            enrolling: None,
            approval: None,
            chatpad: Some(true),
            next_full_power: Some(now),
        }
    }

    fn retirement(&self) -> Option<Retirement> {
        self.endpoints.get(&0)?.retirement
    }

    fn connected(&self) -> bool {
        self.link == Link::Encrypted
            && self.enrolling.is_none()
            && !self.awaiting_discovery()
            && self
                .endpoints
                .get(&0)
                .is_none_or(|ep| ep.config.is_none() && ep.start_request.is_none())
    }

    fn input_ready(&self) -> bool {
        self.connected() && self.endpoints.get(&0).is_some_and(|ep| ep.input_seen)
    }

    fn gamepad_ready(&self) -> bool {
        self.connected() && self.endpoints.get(&0).is_some_and(Endpoint::gamepad_ready)
    }

    fn primary_gamepad(&self) -> bool {
        self.endpoints
            .get(&0)
            .is_some_and(|ep| ep.identity.is_some() && ep.gamepad_layout)
    }

    fn setup_retrying(&self, now: Instant) -> bool {
        if let Link::KeyInstalled { deadline, .. } = self.link {
            return now >= deadline - Link::CONFIRM_TIMEOUT + Link::CONFIRM_RETRY;
        }
        self.endpoints.get(&0).is_some_and(|ep| {
            ep.authentication_retrying(now)
                || ep
                    .start_request
                    .as_ref()
                    .is_some_and(RequestTimer::retrying)
                || ep.request.as_ref().is_some_and(|request| {
                    ep.rx.retrying(4) || (ep.protected && request.retrying())
                })
        })
    }

    fn empty_setup_poll(&mut self, now: Instant) -> Option<(bool, gip::Ack)> {
        let protected = match self.link {
            Link::Open { deadline } if now < deadline => false,
            Link::Encrypted => true,
            _ => return None,
        };
        let ep = self
            .endpoints
            .get_mut(&0)
            .filter(|ep| ep.protected == protected)?;
        // This is a fresh host-managed Wi-Fi poll with no commands queued.
        // The last normal retry has therefore had both Identify windows.
        if ep.idle_identify == IdleIdentify::AwaitingPoll
            && ep.request.as_ref().is_some_and(RequestTimer::last_attempt)
        {
            ep.idle_identify = IdleIdentify::Ready;
        }
        let ack = ep
            .rx
            .retry_on_poll(now, ep.request.is_some(), ep.auth_deadline)?;
        Some((protected, ack))
    }

    fn stop_outputs(&mut self, id: u8, radio: &impl Wireless) {
        if self.link != Link::Encrypted {
            return;
        }
        let transmit = |data: &[u8], delivery| radio.submit_gip(id, self.mac, true, data, delivery);
        for (&index, ep) in &mut self.endpoints {
            let route = Route {
                transmit: &transmit,
                id,
                index,
            };
            if let Err(e) = ep.stop_outputs(&route) {
                eprintln!(
                    "{}: stopping controller feedback: {e}",
                    route.label(&ep.name)
                );
            }
        }
    }

    fn awaiting_discovery(&self) -> bool {
        self.endpoints
            .get(&0)
            .is_some_and(|ep| ep.protected && (ep.request.is_some() || ep.starting_gamepad()))
    }

    fn fresh(&mut self, pn: Option<wire::PacketNumber>) -> bool {
        let Some(pn) = pn else {
            // A peer that supplied CCMP packet numbers cannot switch them off.
            return self.counters.is_none();
        };
        let last = &mut self.counters.get_or_insert([0; 16])[usize::from(pn.tid)];
        if pn.value <= *last {
            return false;
        }
        *last = pn.value;
        true
    }

    fn label(&self, slot: u8) -> String {
        let name = self.endpoints.get(&0).map_or("", |ep| ep.name.as_str());
        device_name::label(slot, 0, name)
    }

    fn receive(
        &mut self,
        id: u8,
        mut data: &[u8],
        transmit: &dyn Fn(&[u8], gip::Delivery) -> io::Result<()>,
        test: &mut TriggerTest,
    ) -> io::Result<()> {
        if matches!(self.link, Link::KeyInstalled { .. }) {
            return Ok(());
        }
        while let Some((frame, rest)) = Frame::decode(data) {
            let wire_len = data.len() - rest.len();
            data = rest;
            if frame.valid_flags() && frame.valid_report(wire_len) {
                let index = frame.endpoint();
                if self.enrolling.is_some()
                    && (index != 0
                        || frame.flags & SYSTEM == 0
                        || frame.command != 4
                        || !self.awaiting_discovery())
                {
                    continue;
                }
                if self.awaiting_discovery() && !self.endpoints[&0].accepts_discovery(frame) {
                    continue;
                }
                if self.link != Link::Encrypted {
                    // A primary headset can acknowledge START with capture before authentication.
                    // Its desktop streams are attached only when encryption is confirmed.
                    let allowed = match frame.command {
                        1..=6 | 8 => true,
                        0x60 => {
                            frame.flags == SYSTEM
                                && self.endpoints.get(&0).is_some_and(|ep| ep.audio.is_some())
                        }
                        _ => false,
                    };
                    if index != 0 || frame.flags & SYSTEM == 0 || !allowed {
                        continue;
                    }
                }
                let route = Route {
                    transmit,
                    id,
                    index,
                };
                let parent = if index != 0 && frame.command == 4 {
                    self.endpoints.get(&0).and_then(|ep| ep.identity)
                } else {
                    None
                };
                let endpoint = self.endpoints.entry(index).or_default();
                // Late capture, status and ACK requests from a stopped or
                // failed accessory cannot rebuild state or fill the queue.
                if endpoint.detached && (frame.command != 2 || frame.flags & SYSTEM == 0) {
                    continue;
                }
                if endpoint.held.is_some()
                    && (frame.flags & SYSTEM == 0 || !matches!(frame.command, 2 | 3))
                {
                    continue;
                }
                let previous = endpoint.identity;
                endpoint.protected = self.link == Link::Encrypted;
                endpoint.defer_activation = if index == 0 {
                    self.enrolling.is_some()
                } else {
                    self.chatpad != Some(true)
                };
                endpoint
                    .receive(
                        &route,
                        frame,
                        parent,
                        self.counters.is_none(),
                        test,
                        &mut self.rx_stats,
                    )
                    .inspect_err(|e| {
                        eprintln!(
                            "Slot {id}.{index} handling GIP command {:#04x}: {e}",
                            frame.command
                        );
                    })?;
                if endpoint.key.is_some() {
                    break;
                }
                if index == 0 && previous.is_some() && previous != endpoint.identity {
                    if endpoint.identity.is_none() || !matches!(self.link, Link::Open { .. }) {
                        endpoint.retirement.get_or_insert(Retirement::Reset);
                    }
                    self.endpoints.retain(|&index, _| index == 0);
                    if self.retirement().is_some() {
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn tick(
        &mut self,
        id: u8,
        transmit: &dyn Fn(&[u8], gip::Delivery) -> io::Result<()>,
        test: &mut TriggerTest,
        bonds: &Bonds,
    ) -> io::Result<()> {
        if matches!(self.link, Link::KeyInstalled { .. }) {
            return Ok(());
        }
        let rumble_enabled = bonds.rumble_enabled(self.mac);
        for (&index, endpoint) in &mut self.endpoints {
            let now = Instant::now();
            if self.link == Link::Encrypted && self.enrolling.is_none() && endpoint.held.is_none() {
                endpoint
                    .battery
                    .service(self.mac, id, index, &endpoint.name, now);
            }
            endpoint.tick(
                &Route {
                    transmit,
                    id,
                    index,
                },
                test,
                now,
                rumble_enabled,
            )?;
            if endpoint.retirement.is_some() {
                break;
            }
        }
        self.refresh_power(
            &Route {
                transmit,
                id,
                index: 0,
            },
            bonds,
            Instant::now(),
        )
    }

    fn refresh_power(&mut self, route: &Route, bonds: &Bonds, now: Instant) -> io::Result<()> {
        let Some(due) = self.next_full_power else {
            return Ok(());
        };
        // Require new use since the last refresh window. A plugged-in
        // accessory, background status and the audio clock don't count.
        if now >= due
            && self
                .endpoints
                .iter()
                .any(|(&index, ep)| ep.accessory_used(index, due))
            && self.connected()
            && let Some(primary) = self.endpoints.get_mut(&0)
            && primary.protected
            && primary.retirement.is_none()
        {
            if bonds.keep_awake_enabled(self.mac) {
                primary.send(route, 5, SYSTEM, &[gip::FULL_POWER])?;
                self.next_full_power = Some(now + FULL_POWER_INTERVAL);
            } else {
                // Ignore input from the disabled period if the user turns
                // this back on long after the last key press.
                self.next_full_power = Some(now);
            }
        }
        Ok(())
    }
}

impl Endpoint {
    fn accessory_used(&self, index: u8, since: Instant) -> bool {
        if !self.protected || self.detached || self.held.is_some() {
            return false;
        }
        // Audio may also belong to a standalone wireless headset. The
        // primary controller already counts its own physical controls.
        let recent = |time: Option<Instant>| time.is_some_and(|at| at >= since);
        recent(self.audio.as_ref().and_then(|audio| audio.last_use))
            || recent(self.hid.as_ref().and_then(|hid| hid.last_activity))
            || (index != 0 && recent(self.pad.as_ref().and_then(Pad::last_activity)))
    }

    fn starting_gamepad(&self) -> bool {
        self.protected && self.pending_gamepad.is_some() && self.start_request.is_some()
    }

    fn gamepad_ready(&self) -> bool {
        self.input_seen
            || (self.protected
                && self.gamepad_layout
                && self.pad.is_some()
                && self.start_request.is_none())
    }

    fn accepts_discovery(&self, frame: Frame<'_>) -> bool {
        if frame.endpoint() != 0 {
            return false;
        }
        if frame.flags & SYSTEM != 0 && frame.command == 3 {
            return true;
        }
        if self.pending_gamepad.is_none() {
            return frame.flags & SYSTEM != 0 && frame.command == 4;
        }
        // The idle request has its own ACK. It can precede the capabilities
        // response, but cannot advance discovery or acknowledge START.
        frame.capabilities().is_some()
            || (self.request.is_some() && frame.capabilities_error().is_some())
            || (frame.command == gip::KEEPALIVE && frame.flags == SYSTEM | gip::ACME)
            || (self.starting_gamepad()
                && matches!(
                    (frame.flags & !gip::ACME, frame.command),
                    (SYSTEM, 7) | (0, 0x0c | 0x20 | 0x26)
                ))
    }

    fn queue_startup_input(&mut self, input: AuxiliaryInput) {
        // Preserve transitions in arrival order. Under sustained input,
        // evict only a superseded state, never the last state of a control.
        let queue = &mut self.startup_inputs;
        if queue.len() == 32 {
            let superseded = queue.iter().enumerate().find(|(i, old)| {
                queue
                    .iter()
                    .skip(i + 1)
                    .any(|new| std::mem::discriminant(new) == std::mem::discriminant(*old))
            });
            // 32 entries from three control groups always contain a repeat.
            queue.remove(superseded.unwrap().0);
        }
        queue.push_back(input);
    }

    fn get_capabilities(&mut self, route: &Route) -> io::Result<()> {
        self.send(route, gip::EXTENDED, SYSTEM | gip::ACME, &[0])
    }

    fn identify_while_idle(&mut self, route: &Route) -> io::Result<()> {
        self.send(route, 5, SYSTEM, &[1])?;
        self.send(route, 4, SYSTEM, &[])
    }

    fn set_nickname(&mut self, name: Option<&str>) {
        self.battery.set_nickname(name);
        if self.pad.is_none() {
            self.input_nickname = name.map(str::to_owned);
        }
    }

    fn send(&mut self, route: &Route, cmd: u8, flags: u8, payload: &[u8]) -> io::Result<()> {
        let mut flags = flags;
        if flags & SYSTEM == 0
            && let Some(message) = self.messages.downstream(cmd)
        {
            if payload.len() > message.maximum {
                return Err(io::Error::other(
                    "vendor message exceeds advertised maximum",
                ));
            }
            if message.reliable {
                flags |= gip::ACME;
            }
            // Only full motor updates coalesce. At most one per endpoint
            // can be pending. All replacements reserve the same next ID.
            if message.sequenced && cmd == 9 && matches!(payload, [0, 15, _, _, _, _, _, _, _]) {
                let counter = self.motor_sequence.get_or_insert_default();
                let sequence = counter.load(Ordering::Relaxed).wrapping_add(1).max(1);
                return (route.transmit)(
                    &gip::packet(cmd, flags | route.index, sequence, payload),
                    gip::Delivery::Motor {
                        counter: counter.clone(),
                        sequence,
                    },
                );
            }
        }
        (route.transmit)(
            &self.packet(route.index, cmd, flags, payload),
            gip::Delivery::Ordinary,
        )
    }

    fn next_sequence(&mut self, cmd: u8, flags: u8) -> u8 {
        // MS-GIPUSB Table 15. A retransmission reuses its original packet.
        let counter = match (flags & SYSTEM != 0, cmd) {
            (false, _) => self.vendor_sequences.entry(cmd).or_default(),
            (true, 6) => &mut self.security_sequence,
            (true, gip::EXTENDED) => &mut self.extended_sequence,
            (true, 0x60) => &mut self.audio_sequence,
            _ => &mut self.system_sequence,
        };
        *counter = counter.wrapping_add(1).max(1);
        *counter
    }

    fn packet(&mut self, index: u8, cmd: u8, flags: u8, payload: &[u8]) -> Vec<u8> {
        gip::packet(cmd, flags | index, self.next_sequence(cmd, flags), payload)
    }

    fn reset(&mut self, route: &Route, test: &mut TriggerTest) {
        if route.index == 0 {
            test.cancel(route.id, &self.name, "disconnect");
        }
        // A failed protected discovery can be retried within the original
        // grace period. Only the neutral input device survives a reset.
        let returning = if route.index == 0 && self.protected {
            PausedPad::take(self, Instant::now(), gamepads::GRACE)
        } else {
            None
        };
        *self = Self {
            returning,
            // Preserve final diagnostics until the primary is removed.
            name: if route.index == 0 {
                std::mem::take(&mut self.name)
            } else {
                String::new()
            },
            ..Self::default()
        };
    }

    fn fail(&mut self, route: &Route, test: &mut TriggerTest, reason: Retirement) {
        if route.index != 0 {
            eprintln!(
                "{}: {}",
                route.label(&self.name),
                reason.message(self.protected)
            );
        }
        self.reset(route, test);
        if route.index == 0 {
            wifi::diagnose::failure(reason);
            self.retirement = Some(reason);
        }
    }

    fn receive(
        &mut self,
        route: &Route,
        frame: Frame<'_>,
        parent: Option<Identity>,
        check_duplicates: bool,
        test: &mut TriggerTest,
        reception: &mut diagnostics::Reception,
    ) -> io::Result<()> {
        let now = Instant::now();
        // Once metadata arrives, preserve fragment recovery, validation
        // errors and their deadlines, even if the transfer later stalls.
        if frame.command == 4 && frame.flags & SYSTEM != 0 {
            self.idle_identify = IdleIdentify::Disabled;
        }
        // Command 0x0c is vendor-defined. Apply the input framing rule
        // only when this endpoint uses it for separate Elite paddles.
        if frame.is_fragment()
            && frame.flags & SYSTEM == 0
            && frame.command == 0x0c
            && self
                .pad
                .as_ref()
                .is_some_and(|pad| pad.profile.paddles == Some(metadata::Paddles::Separate))
        {
            return Ok(());
        }
        let startup = if self.starting_gamepad() && matches!(frame.command, 7 | 0x0c | 0x26) {
            let Some(input) = self
                .pending_gamepad
                .as_ref()
                .and_then(|p| AuxiliaryInput::decode(p, frame.command, frame.payload))
            else {
                return Ok(());
            };
            Some(input)
        } else {
            None
        };
        let mut frame = frame;
        let vendor_message = if frame.flags & SYSTEM == 0 {
            self.messages.upstream(frame.command)
        } else {
            None
        };
        let reliable = vendor_message.is_some_and(|m| m.reliable);
        // Fragment flow control already handles the first and last data,
        // explicit requests and periodic ACKs for a reliable transfer.
        if reliable && !frame.is_fragment() {
            frame.flags |= gip::ACME;
        }
        if self.protected
            && route.index == 0
            && frame.command == gip::EXTENDED
            && frame.flags & SYSTEM != 0
        {
            self.extended.expire(now, &mut self.rx);
            if frame.is_fragment()
                && (!self.extended.awaiting_response() || !self.extended.accept_fragment(frame))
            {
                return Ok(());
            }
        }
        let result = self.rx.receive(frame, now);
        if let Some(ack) = result.ack {
            (route.transmit)(&ack, gip::Delivery::Ordinary)?;
        }
        let Some(data) = result.message else {
            // The controller numbers its replies independently, especially
            // after reassociation. Once a response starts, reassembly owns
            // recovery even if the request's delivery ACK was lost.
            if frame.command == 6
                && frame.flags & SYSTEM != 0
                && frame.starts_message()
                && !self.security_rx.contains(&frame.sequence)
                && self.identity.is_some_and(Identity::original_xbox_one)
                && self
                    .security
                    .as_ref()
                    .is_some_and(|auth| auth.starts_device_hello(frame.payload))
            {
                self.tx = None;
            }
            return Ok(());
        };
        // Only receivers that strip packet numbers need this replay
        // window. IsReliable requests ACKs, not unique sequence numbers.
        if self.protected
            && check_duplicates
            && matches!(
                (frame.flags & SYSTEM != 0, frame.command),
                (true, 7 | 0x0b | 0x60) | (false, 0x0c | 0x20 | 0x26)
            )
        {
            let mut hash = openssl::sha::Sha256::new();
            hash.update(&[frame.command, frame.flags & SYSTEM, frame.sequence]);
            hash.update(&data);
            let digest = hash.finish();
            if self.recent.contains(&digest) {
                return Ok(());
            }
            if self.recent.len() == 128 {
                self.recent.pop_front();
            }
            self.recent.push_back(digest);
        }
        if self.protected
            && let Some(message) = vendor_message
            && let Some(profile) = self
                .pad
                .as_ref()
                .map(|pad| &pad.profile)
                .or(self.pending_gamepad.as_ref())
            && !matches!(
                profile.layout,
                metadata::Layout::Chatpad | metadata::Layout::Headset
            )
        {
            self.vendor.observe(profile, message, frame.sequence, &data);
        }
        // ACK and deduplicate on arrival, even if a later frame in this
        // packet confirms START. Never let side reports reset its deadline.
        if let Some(input) = startup {
            self.queue_startup_input(input);
            return Ok(());
        }
        let id = route.id;
        let index = route.index;
        match (frame.flags & SYSTEM != 0, frame.command) {
            (true, 1) => {
                if let Some(tx) = &mut self.tx {
                    let action = tx.acknowledge(frame.sequence, &data, now);
                    if matches!(action, gip::TxAck::Send | gip::TxAck::CompleteFragment) {
                        route.send_reliable(tx)?;
                    }
                    if action == gip::TxAck::Done {
                        if tx.command() == ENABLE_PADDLES
                            && self.paddle_input == Some(PaddleInput::Pending)
                        {
                            self.paddle_input = Some(PaddleInput::Acknowledged);
                        }
                        self.tx = None;
                    }
                }
            }
            (true, 6) if self.security.is_some() => {
                if self.security_rx.contains(&frame.sequence) {
                    return Ok(());
                }
                let auth = self.security.as_mut().unwrap();
                let expected = auth.waiting_for();
                match auth.receive(&data) {
                    Ok(Reply::Data(next)) => self.send_security(route, next)?,
                    Ok(Reply::VerifiedDeviceKey(next)) => {
                        wifi::diagnose::verified_identity();
                        session_info!("{}: verified v2 signed device key", route.label(&self.name));
                        self.send_security(route, next)?;
                    }
                    Ok(Reply::VerifiedCertificate(next)) => {
                        wifi::diagnose::verified_identity();
                        session_info!(
                            "{}: verified accessory certificate",
                            route.label(&self.name)
                        );
                        self.send_security(route, next)?;
                    }
                    Ok(Reply::Key(key)) => {
                        let (Some(identity), Some(fingerprint)) = (self.identity, auth.fingerprint)
                        else {
                            self.reset(route, test);
                            return Ok(());
                        };
                        let bond = Bond {
                            issuer: auth.issuer,
                            version: auth.version(),
                            fingerprint,
                            vendor: identity.vendor(),
                            product: identity.product(),
                        };
                        self.auth_version = Some(auth.version());
                        self.security = None;
                        self.tx = None;
                        self.auth_deadline = None;
                        let sequence = self.next_sequence(6, SYSTEM);
                        self.key = Some((key, sequence, bond));
                        wifi::diagnose::verified_finished();
                        session_info!("{}: verified security Finished", route.label(&self.name));
                    }
                    Ok(Reply::Ignore) => return Ok(()),
                    Err(error) => {
                        eprintln!(
                            "{}: security failed: {error} (waiting for {expected})",
                            route.label(&self.name)
                        );
                        self.fail(route, test, Retirement::SecurityFailed);
                        return Ok(());
                    }
                }
                // Only a reply that advanced the exchange consumes a sequence.
                // A stale, out-of-phase message can precede the real reply.
                self.security_rx.push(frame.sequence);
            }
            (true, 2) => {
                if let Some(identity) = Identity::parse(&data) {
                    if self.identity != Some(identity) {
                        self.reset(route, test);
                        self.identity = Some(identity);
                        if index == 0 {
                            wifi::diagnose::hello(identity);
                        }
                        self.name =
                            device_name::hello(identity.vendor(), identity.product(), index == 0);
                        self.battery.identify(identity);
                        self.request = Some(RequestTimer::new(now));
                        session_info!(
                            "{}: Hello ({:04x}:{:04x}), requesting metadata",
                            route.label(&self.name),
                            identity.vendor(),
                            identity.product()
                        );
                        self.send(route, 4, SYSTEM, &[])?;
                    } else if self.start_request.is_none()
                        && (self.pad.is_some() || self.config.is_some())
                    {
                        // The device may have missed our START after identification.
                        self.send(route, 5, SYSTEM, &[0])?;
                    }
                }
            }
            (true, gip::EXTENDED)
                if self.protected && self.pending_gamepad.is_some() && self.request.is_some() =>
            {
                let Some(map) = frame.capabilities() else {
                    // Keep the original deadline. A NOT READY response can
                    // be followed by a valid reply on the next attempt.
                    self.capabilities_error = frame.capabilities_error();
                    return Ok(());
                };
                self.extended.capabilities = Some(*map);
                self.capabilities_error = None;
                self.request = None;
                wifi::diagnose::protected_capabilities();
                self.send(route, 5, SYSTEM, &[0])?;
                self.start_request = Some(RequestTimer::new(now));
            }
            (true, gip::EXTENDED)
                if self.protected && index == 0 && self.extended.awaiting_response() =>
            {
                self.extended.receive(frame, &data);
            }
            (true, 4) if self.request.is_some() => {
                let Some(identity) = self.identity else {
                    return Ok(());
                };
                let [major, minor, _, _] = identity.firmware();
                let vendor = identity.vendor();
                let product = identity.product();
                let (profile, messages) =
                    match metadata::parse(&data, (vendor, product), (major, minor)) {
                        Ok(descriptor) => descriptor,
                        Err(reason) => {
                            // Accept a correction within the original request's retry budget.
                            if self.metadata_error.replace(reason) != Some(reason) {
                                if index == 0 {
                                    wifi::diagnose::metadata(self.protected, data.len(), false);
                                }
                                eprintln!(
                                    "{}: ({vendor:04x}:{product:04x}): {reason}",
                                    route.label(&self.name)
                                );
                            }
                            return Ok(());
                        }
                    };
                if index == 0 && profile.layout == metadata::Layout::Unbound {
                    self.fail(
                        route,
                        test,
                        Retirement::RejectedMetadata("unsupported primary device class"),
                    );
                    return Ok(());
                }
                if (index == 0 && !profile.security)
                    || (profile.layout == metadata::Layout::Chatpad
                        && (index == 0 || !self.protected))
                {
                    self.fail(
                        route,
                        test,
                        Retirement::RejectedMetadata("invalid security or Chatpad role"),
                    );
                    return Ok(());
                }
                if index == 0 {
                    wifi::diagnose::metadata(self.protected, data.len(), true);
                    self.gamepad_layout = profile.layout == metadata::Layout::Gamepad;
                    if !self.protected
                        && profile.layout == metadata::Layout::Gamepad
                        && profile.extended_commands
                    {
                        self.pending_gamepad = Some(profile);
                    }
                }
                self.request = None;
                self.metadata_error = None;
                self.messages = messages;
                self.name = device_name::resolve(
                    profile.layout,
                    vendor,
                    product,
                    index == 0,
                    parent.map(|p| (p.vendor(), p.product())),
                );
                session_info!(
                    "{}: {} {} metadata bytes ({vendor:04x}:{product:04x}, {})",
                    route.label(&self.name),
                    if self.protected {
                        "verified"
                    } else {
                        "accepted"
                    },
                    data.len(),
                    device_name::class(profile.layout)
                );
                self.is_chatpad = profile.layout == metadata::Layout::Chatpad;
                if self.is_chatpad
                    && !profile.hid_range.is_some_and(|(start, end)| {
                        crate::hid::Hid::supports_chatpad(&data[start..end])
                    })
                {
                    self.fail(
                        route,
                        test,
                        Retirement::RejectedMetadata("unsupported Chatpad descriptor"),
                    );
                    return Ok(());
                }
                if self.defer_activation && (index == 0 || self.is_chatpad) {
                    // Do not START the endpoint or publish uinput, UHID, audio
                    // or controls while the user is considering this request.
                    self.held = Some((profile, data.into_owned()));
                    return Ok(());
                }
                self.battery.identify(identity);
                self.activate(route, identity, parent, profile, &data)?;
            }
            (true, 3) if data.len() == 1 || gip::valid_extended_status(&data) => {
                if data[0] >> 6 == 0 {
                    if index == 0 && self.identity.is_some() {
                        self.fail(route, test, Retirement::InactiveStatus);
                    } else {
                        println!("{}: powering off or resetting", route.label(&self.name));
                        self.reset(route, test);
                        self.detached = index != 0;
                    }
                } else if data[0] >> 6 == 2 {
                    // Both legacy and extended Active can confirm START.
                    // Discovery and single-packet checks run before reassembly.
                    self.acknowledge_start(route, test, now)?;
                    self.battery.update(data[0], id, index, &self.name);
                }
            }
            (true, 8) if self.audio.is_some() => {
                let audio = self.audio.as_mut().unwrap();
                let result = audio.control(&data, now);
                self.audio_action(route, Ok(result))?;
            }
            (true, 0x60) if self.audio.is_some() => {
                self.audio.as_mut().unwrap().capture(&data, now);
            }
            (true, 0x0b) => {
                if let Some(hid) = &mut self.hid
                    && let Err(e) = hid.input(&data)
                {
                    eprintln!("{}: HID input failed: {e}", route.label(&self.name));
                    self.reset(route, test);
                }
            }
            (true, 7) => {
                self.deliver_input(route, test, now, |pad| pad.input(7, &data))?;
            }
            (false, cmd)
                if self.config.as_ref().is_some_and(|(p, _)| {
                    p.layout
                        .configuration()
                        .is_some_and(|(_, _, reply)| cmd == reply)
                }) =>
            {
                let (profile, _) = self.config.as_ref().unwrap();
                if data.len() <= profile.config_max
                    && let Some(mut controls) = Controls::parse(profile.layout, &data)
                {
                    let mut configured = *profile;
                    if configured.layout == metadata::Layout::Arcade && configured.input_max == 16 {
                        // This format ends before the optional raw buttons.
                        // Navigation, actuator axes and 0x22 discovery still work.
                        controls.buttons.clear();
                    }
                    configured.rumble &= controls.motors > 0;
                    configured.wheel_force &= controls.force_mask != 0;
                    if configured.layout == metadata::Layout::Wheel {
                        let big_endian = self.messages.upstream(cmd).is_some_and(|m| m.big_endian);
                        self.wheel = Some(crate::accessory::WheelInfo::new(&data, big_endian));
                        self.open_control(route);
                    }
                    if configured.layout == metadata::Layout::Arcade
                        && data[0] != 0
                        && self.messages.upstream(0x22).is_some_and(|m| {
                            m.maximum >= crate::accessory::ArcadeButtons::REPORT_BYTES
                        })
                    {
                        self.arcade = Some(crate::accessory::ArcadeButtons::new(data[0]));
                        self.open_control(route);
                        self.send(route, 10, 0, &[0x22])?;
                    }
                    if configured.flight_leds && (data[2] != 0 || data[3] != 0) {
                        self.lights = Some(crate::accessory::Lights::new(data[2], data[3], now));
                        self.open_control(route);
                        if data[2] > 0 {
                            self.send(route, 1, 0, &[0])?
                        }
                    }
                    self.bind_pad(self.identity.unwrap(), configured, Some(controls), route);
                    self.config = None;
                    self.stop_vibration(route)?;
                }
            }
            (false, 0x22) if let Some(buttons) = &mut self.arcade => buttons.accept(&data),
            (false, 1) if self.lights.is_some() => {
                if let Some(next) = self
                    .lights
                    .as_mut()
                    .unwrap()
                    .accept(frame.sequence, &data, now)
                {
                    self.send(route, 1, 0, &[next])?;
                }
            }
            (false, cmd @ (0x0c | 0x20 | 0x26)) => {
                if cmd == 0x20
                    && let Some(profile) = self.pending_gamepad
                {
                    if !self.protected || self.request.is_some() {
                        return Ok(());
                    }
                    if !profile.accepts_main_input(data.len()) {
                        reception.rejected_size(profile.input_max, data.len());
                        return Ok(());
                    }
                    // The first report can arrive before the active status.
                    self.acknowledge_start(route, test, now)?;
                }
                let delivered =
                    self.deliver_input(route, test, now, |pad| pad.input(cmd, &data))?;
                if delivered && cmd == 0x0c {
                    self.paddle_input = Some(PaddleInput::Observed);
                }
                if cmd == 0x20
                    && let Some(pad) = &self.pad
                {
                    if !delivered {
                        if index == 0
                            && pad.profile.layout == metadata::Layout::Gamepad
                            && data.len() != pad.profile.input_max
                        {
                            reception.rejected_size(pad.profile.input_max, data.len());
                        }
                        return Ok(());
                    }
                    if index == 0 {
                        reception.delivered(Instant::now());
                    }
                    if let Some(wheel) = &mut self.wheel {
                        wheel.update(&data, pad.profile.big_endian);
                    }
                    if index == 0
                        && self.check.is_none()
                        && pad.rumble_enabled
                        && pad.profile.rumble
                        && pad.profile.layout == metadata::Layout::Gamepad
                    {
                        test.select(id, &self.name, &data, pad.profile.big_endian, now);
                    }
                    if !self.input_seen {
                        if index == 0 && self.protected {
                            wifi::diagnose::delivered();
                        }
                        self.input_seen = true;
                        self.pending_gamepad = None;
                        self.start_request = None;
                        self.reserved_until = None;
                        session_info!("{}: first input report delivered", route.label(&self.name));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn activate(
        &mut self,
        route: &Route,
        identity: Identity,
        parent: Option<Identity>,
        profile: metadata::Profile,
        metadata: &[u8],
    ) -> io::Result<()> {
        let index = route.index;
        if profile.layout != metadata::Layout::Gamepad {
            self.returning = None;
        }
        let descriptor = profile
            .hid_range
            .map_or(&[][..], |(start, end)| &metadata[start..end]);
        if let Some((start, end)) = profile.audio_range {
            self.audio = crate::audio::Audio::new(
                &metadata[start..end],
                (identity.vendor(), identity.product()),
                Instant::now(),
            );
            if self.audio.is_none() {
                eprintln!(
                    "{}: has no supported headset PCM format",
                    route.label(&self.name)
                );
            }
        }
        if self.audio.is_none() {
            // START enables standard status even without a usable class or PCM format.
            self.send(route, 5, SYSTEM, &[0])?;
            if index == 0 && (!self.protected || profile.layout == metadata::Layout::Gamepad) {
                self.start_request = Some(RequestTimer::new(Instant::now()));
            }
            if profile.layout == metadata::Layout::Unbound {
                eprintln!(
                    "{}: has no handler for its preferred types",
                    route.label(&self.name)
                );
                return Ok(());
            }
            // Initialize the Guide light once per connection, even when
            // command 0x0a was omitted from the advertised command list.
            if !self.protected || (index != 0 && (profile.led || profile.guide)) {
                self.light(route, check::STEADY)?;
            }
        }
        if index == 0 && !self.protected {
            return Ok(());
        }
        self.start_input(route, identity, profile, descriptor, parent)
    }

    fn enable_paddles(&mut self, route: &Route, profile: metadata::Profile) -> io::Result<()> {
        if profile.paddles == Some(metadata::Paddles::Separate) {
            let sequence = self.next_sequence(ENABLE_PADDLES, 0);
            self.tx = Some(route.start_reliable(ENABLE_PADDLES, 0, sequence, vec![7, 0])?);
            self.paddle_input = Some(PaddleInput::Pending);
        }
        Ok(())
    }

    fn start_input(
        &mut self,
        route: &Route,
        identity: Identity,
        profile: metadata::Profile,
        descriptor: &[u8],
        parent: Option<Identity>,
    ) -> io::Result<()> {
        let (id, index) = (route.id, route.index);
        self.protected = true;
        self.extended.advertised = index == 0 && profile.extended_commands;
        self.enable_paddles(route, profile)?;
        if self.audio.is_some()
            || (index == 0
                && !matches!(
                    profile.layout,
                    metadata::Layout::Headset | metadata::Layout::Chatpad
                ))
        {
            self.open_control(route);
        }
        if let Some(audio) = &mut self.audio {
            let name = format!("{} [{id}.{index}]", self.name);
            audio.attach(
                route.address(),
                &name,
                parent.unwrap_or(identity).device_id(),
                Instant::now(),
            );
        }
        if profile.layout == metadata::Layout::Chatpad {
            #[cfg(test)]
            if self.record_input {
                let (hid, reader) = crate::hid::Hid::test_pair()?;
                self.hid = Some(hid);
                self.recorded_hid = Some(reader);
                return Ok(());
            }
            match crate::hid::Hid::create(
                &self.name,
                identity,
                &format!("xax/{id}/{index}"),
                descriptor,
            ) {
                Ok(hid) => self.hid = Some(hid),
                Err(e) => {
                    eprintln!("{}: could not open chatpad: {e}", route.label(&self.name));
                    return Ok(());
                }
            }
        }
        if let Some((command, payload, _)) = profile.layout.configuration() {
            self.config = Some((profile, RequestTimer::new(Instant::now())));
            self.send(route, command, 0, payload)?;
        } else if !matches!(
            profile.layout,
            metadata::Layout::Chatpad | metadata::Layout::Headset
        ) || profile.guide
        {
            self.bind_pad(identity, profile, None, route);
        }
        self.stop_vibration(route)
    }

    fn stop_outputs(&mut self, route: &Route) -> io::Result<()> {
        let result = self.restore_outputs(route, true);
        if self.pad.as_ref().is_some_and(|p| p.wheel.is_some()) {
            self.send(route, 5, SYSTEM, &[5])?;
        }
        result
    }

    fn stop_vibration(&mut self, route: &Route) -> io::Result<()> {
        if self.pad.as_ref().is_some_and(|p| p.profile.rumble) {
            self.rumble(route, &stop_rumble())?;
        }
        Ok(())
    }

    fn open_control(&mut self, route: &Route) {
        if self.control.is_some() {
            return;
        }
        let id = route.address();
        match control_socket::accessory(&id).and_then(control_socket::Server::new) {
            Ok(server) => {
                self.control = Some(server);
                println!(
                    "{}: accessory controls available via xax control {id}",
                    route.label(&self.name)
                );
            }
            Err(e) => eprintln!(
                "{}: accessory controls unavailable: {e}",
                route.label(&self.name)
            ),
        }
    }

    fn accessory_command(
        &mut self,
        route: &Route,
        request: &str,
        now: Instant,
    ) -> io::Result<String> {
        let args: Vec<_> = request.split_ascii_whitespace().collect();
        let error = io::Error::other;
        match args.as_slice() {
            [state @ ("full-power" | "reset")]
                if route.index == 0 && self.protected && self.start_request.is_none() =>
            {
                let value = if *state == "full-power" {
                    gip::FULL_POWER
                } else {
                    7
                };
                self.send(route, 5, SYSTEM, &[value])?;
                Ok(format!("{state} requested"))
            }
            ["vendor", args @ ..] => self.vendor.info(&self.messages, args),
            ["leds", args @ ..] => self
                .lights
                .as_ref()
                .ok_or(error("no flight-stick LEDs"))?
                .info(args)
                .map_err(error),
            ["led", args @ ..] => {
                let bytes = self
                    .lights
                    .as_ref()
                    .ok_or(error("no flight-stick LEDs"))?
                    .set(args)
                    .map_err(error)?;
                self.send(route, 2, 0, &bytes)?;
                Ok("LED command sent".into())
            }
            ["buttons"] => self
                .arcade
                .as_ref()
                .map(|buttons| buttons.info())
                .ok_or(error("no arcade button information")),
            ["wheel"] => self
                .wheel
                .as_ref()
                .map(|wheel| wheel.info())
                .ok_or(error("no wheel configuration")),
            ["angle", degrees] => {
                let wheel = self.wheel.as_ref().ok_or(error("no wheel configuration"))?;
                let big_endian = self.messages.downstream(10).is_some_and(|m| m.big_endian);
                let request = wheel.angle(degrees, big_endian).map_err(error)?;
                self.send(route, 10, 0, &request)?;
                Ok("wheel angle requested".into())
            }
            ["power"] => {
                let power = self
                    .wheel
                    .as_ref()
                    .and_then(|w| w.power)
                    .ok_or(error("waiting for a wheel power report"))?;
                Ok(format!("wheel power {power}/255"))
            }
            ["power", level] if self.pad.as_ref().is_some_and(|p| p.wheel.is_some()) => {
                let level = level
                    .parse::<u8>()
                    .map_err(|_| error("power must be 0 to 255"))?;
                self.send(route, 10, 0, &[2, level, 0])?;
                Ok("wheel power request sent".into())
            }
            ["force"] => self
                .pad
                .as_ref()
                .and_then(|p| p.wheel.as_ref())
                .map(|w| format!("force axis mask 0x{:02x}", w.mask))
                .ok_or(error("no wheel force feedback")),
            ["force", axis, value, ms] => {
                let w = self
                    .pad
                    .as_mut()
                    .and_then(|p| p.wheel.as_mut())
                    .ok_or(error("no wheel force feedback"))?;
                w.direct(
                    axis.parse().map_err(|_| error("invalid axis"))?,
                    value.parse().map_err(|_| error("invalid signed force"))?,
                    ms.parse()
                        .map_err(|_| error("invalid duration in milliseconds"))?,
                    now,
                )
                .map_err(error)?;
                Ok("wheel force scheduled".into())
            }
            ["mixer"] => self
                .audio
                .as_ref()
                .ok_or(error("no headset mixer"))?
                .mixer_info()
                .map_err(error),
            ["mixer", name, value] | ["mixer", name, value, _] => {
                let audio = self.audio.as_mut().ok_or(error("no headset mixer"))?;
                if let Some(instance) = args.get(3)
                    && instance.parse().ok() != Some(audio.mixer.instance)
                {
                    return Err(error("Headset changed. Reopen the menu."));
                }
                let bytes = audio.mixer_request(name, value, now).map_err(error)?;
                self.send(route, 8, SYSTEM, &bytes)?;
                Ok("volume request sent".into())
            }
            _ => Err(error(
                "expected capabilities, serial, telemetry, vendor [type], full-power, reset, buttons, wheel, angle degrees, leds, led, force, power or mixer",
            )),
        }
    }
    fn deliver_input(
        &mut self,
        route: &Route,
        test: &mut TriggerTest,
        now: Instant,
        deliver: impl FnOnce(&mut Pad) -> io::Result<bool>,
    ) -> io::Result<bool> {
        self.expire_reservation(route, test, now);
        // Playback can arrive between protected identification and the first
        // report, while the motor stop command is still in its quiet period.
        if self.reserved_until.is_some()
            && let Some(pad) = &mut self.pad
            && let Err(error) = pad.feedback(false)
        {
            self.recover_input(route, test, error)?;
        }
        let Some(pad) = &mut self.pad else {
            return Ok(false);
        };
        match deliver(pad) {
            Ok(delivered) => Ok(delivered),
            Err(error) => {
                // Recovery publishes the combined state, including this report, once.
                self.recover_input(route, test, error)?;
                Ok(self.pad.is_some())
            }
        }
    }

    fn recover_input(
        &mut self,
        route: &Route,
        test: &mut TriggerTest,
        error: io::Error,
    ) -> io::Result<()> {
        eprintln!(
            "{}: Linux input device failed: {error}",
            route.label(&self.name)
        );
        if route.index == 0 {
            test.cancel(route.id, &self.name, "input device failed");
        }
        // Radio errors here still belong to the adapter. Only uinput errors
        // are local to this endpoint, even when both report ENODEV.
        self.stop_outputs(route)?;
        // Allow one rebuild per connection. Never retain a failed handle for reconnect.
        if self.rebuilt_input {
            self.pad = None;
            self.fail(route, test, Retirement::InputFailed);
        } else {
            self.rebuilt_input = true;
            self.rebind_input(route, test);
        }
        Ok(())
    }

    // A matching device can finish identification just before the deadline.
    // Expire the old handle even if the first report beats the next timer tick.
    fn expire_reservation(&mut self, route: &Route, test: &mut TriggerTest, now: Instant) {
        if self.reserved_until.is_some_and(|until| now >= until) {
            self.rebind_input(route, test);
        }
    }

    fn rebind_input(&mut self, route: &Route, test: &mut TriggerTest) {
        self.reserved_until = None;
        if let Some(pad) = self.pad.take()
            && let Some(identity) = self.identity
        {
            let profile = pad.profile;
            let (controls, state) = pad.into_recovery();
            self.bind_pad(identity, profile, controls, route);
            if let Some(replacement) = &mut self.pad {
                match replacement.restore(state) {
                    Ok(()) => return,
                    Err(error) => eprintln!(
                        "{}: restoring input failed: {error}",
                        route.label(&self.name)
                    ),
                }
                self.pad = None;
            }
        }
        self.fail(route, test, Retirement::InputFailed);
    }

    fn bind_pad(
        &mut self,
        identity: Identity,
        profile: metadata::Profile,
        controls: Option<Controls>,
        route: &Route,
    ) {
        // Primary discovery has verified metadata or a protected gamepad startup.
        PausedPad::service(&mut self.returning, Instant::now());
        if let Some(paused) = self.returning.take()
            && paused.identity == identity
            && paused.input_nickname == self.input_nickname
            && paused.pad.profile == profile
        {
            // Failed startup must not renew the original reconnect window.
            self.reserved_until = Some(paused.until);
            self.pad = Some(paused.pad);
            return;
        }
        #[cfg(test)]
        if self.record_input {
            self.pad = Some(Pad::recording_with_controls(profile, controls));
            return;
        }
        let (vendor, product) = (identity.vendor(), identity.product());
        let [major, minor, build, revision] = identity.firmware();
        let version = (major << 8) | minor;
        let result = Pad::create(
            route.id,
            &self.name,
            self.input_nickname.as_deref(),
            (vendor, product),
            version,
            profile,
            controls,
        );
        let pad = match result {
            Ok(pad) => pad,
            Err(error) => {
                eprintln!(
                    "{}: creating Linux input device failed: {error}",
                    route.label(&self.name)
                );
                // A local bind failure needs a disassociation, unlike a reset
                // reported by the controller. Keep accessory failures local.
                if route.index == 0 {
                    self.retirement = Some(Retirement::InputFailed);
                }
                self.identity = None;
                return;
            }
        };
        self.pad = Some(pad);
        session_info!(
            "{}: input ready ({vendor:04x}:{product:04x}, firmware {major}.{minor}.{build}.{revision}, {})",
            route.label(&self.name),
            device_name::class(profile.layout)
        );
    }

    fn audio_action(
        &mut self,
        route: &Route,
        result: io::Result<Option<crate::audio::Action>>,
    ) -> io::Result<()> {
        use crate::audio::Action;
        match result {
            Ok(Some(Action::Configure(request))) => {
                self.send(route, 5, SYSTEM, &[1])?;
                self.send(route, 8, SYSTEM, &request)
            }
            Ok(Some(Action::Start)) => {
                if route.index == 0
                    && !self.protected
                    && self.security.is_none()
                    && self.auth_deadline.is_none()
                {
                    self.start_request
                        .get_or_insert_with(|| RequestTimer::new(Instant::now()));
                }
                self.send(route, 5, SYSTEM, &[0])
            }
            Ok(Some(Action::Stop)) => self.send(route, 5, SYSTEM, &[1]),
            Ok(Some(Action::Volume(levels))) => self.send(route, 8, SYSTEM, &levels),
            Ok(Some(Action::Render(pcm))) => self.send(route, 0x60, SYSTEM, &pcm),
            Ok(None) => Ok(()),
            Err(e) => {
                eprintln!("{}: audio stopped: {e}", route.label(&self.name));
                let stop = self.send(route, 5, SYSTEM, &[1]);
                if route.index == 0 {
                    self.audio = None;
                    self.control = None;
                } else {
                    // Drop this expansion only. A new Hello, even with
                    // the same identity, must run discovery again.
                    *self = Self {
                        detached: true,
                        ..Default::default()
                    };
                }
                stop
            }
        }
    }

    fn acknowledge_start(
        &mut self,
        route: &Route,
        test: &mut TriggerTest,
        now: Instant,
    ) -> io::Result<()> {
        if self.starting_gamepad()
            && let (Some(identity), Some(profile)) = (self.identity, self.pending_gamepad)
        {
            // A resting gamepad can stay quiet until a control changes.
            // Bind first, then deliver only the changes we actually received.
            self.battery.identify(identity);
            self.start_input(route, identity, profile, &[], None)?;
            self.start_request = None;
            self.reserved_until = None;
            while let Some(input) = self.startup_inputs.pop_front() {
                let delivered = self
                    .deliver_input(route, test, now, |pad| pad.auxiliary(input).map(|()| true))?;
                if delivered && matches!(input, AuxiliaryInput::Paddles(..)) {
                    self.paddle_input = Some(PaddleInput::Observed);
                }
            }
        } else if self.protected
            && self.gamepad_layout
            && self.pad.is_some()
            && self.start_request.take().is_some()
        {
            // Protected Identify already bound the pad. As with Get
            // Capabilities, Active need not be followed by input at rest.
            self.reserved_until = None;
        } else if !self.protected && self.start_request.take().is_some() {
            let (auth, hello) = Exchange::begin()?;
            // START enables reports before authentication. On the original
            // Xbox One pad a moving stick can consume every wake and starve
            // security replies. Pause once, then resume after protected
            // discovery through the normal START path.
            if route.index == 0 && self.identity.is_some_and(Identity::original_xbox_one) {
                self.send(route, 5, SYSTEM, &[1])?;
            }
            if route.index == 0 {
                wifi::diagnose::authenticating();
            }
            self.security = Some(auth);
            self.send_security(route, hello)?;
        }
        Ok(())
    }

    fn authentication_retrying(&self, now: Instant) -> bool {
        self.auth_deadline.is_some_and(|deadline| now < deadline)
            && (self.rx.retrying(6) || self.tx.as_ref().is_some_and(gip::Reliable::retrying))
    }

    fn send_security(&mut self, route: &Route, data: Vec<u8>) -> io::Result<()> {
        let sequence = self.next_sequence(6, SYSTEM);
        self.tx = Some(route.start_reliable(6, SYSTEM, sequence, data)?);
        self.auth_deadline = Some(Instant::now() + Duration::from_secs(4));
        Ok(())
    }

    fn rumble(&mut self, route: &Route, payload: &[u8; 9]) -> io::Result<()> {
        let Some(pad) = &self.pad else {
            return Ok(());
        };
        let (cmd, bytes) = pad.vibration(payload);
        self.send(route, cmd, 0, &bytes)?;
        self.next_rumble = Some(Instant::now() + Duration::from_millis(RUMBLE_TICK_MS));
        Ok(())
    }

    fn tick(
        &mut self,
        route: &Route,
        test: &mut TriggerTest,
        now: Instant,
        rumble_enabled: bool,
    ) -> io::Result<()> {
        PausedPad::service(&mut self.returning, now);
        if let Some(lights) = &mut self.lights
            && lights.expired(now)
        {
            eprintln!(
                "{}: flight-stick LED descriptor query timed out",
                route.label(&self.name)
            );
            lights.stop_discovery();
        }
        self.extended.expire(now, &mut self.rx);
        self.extended.flush(now);
        if let Some(server) = &mut self.control
            && let Some((peer, request)) = server.poll(now).inspect_err(|e| {
                eprintln!(
                    "{} polling accessory control socket: {e}",
                    route.label(&self.name)
                );
            })?
        {
            self.control_request(route, peer, &request, now);
        }
        if let Some(audio) = &mut self.audio {
            let result = audio.tick(now);
            self.audio_action(route, result)?;
        }
        if let Some(hid) = &mut self.hid
            && let Err(e) = hid.service(None)
        {
            eprintln!("{}: UHID failed: {e}", route.label(&self.name));
            self.reset(route, test);
        }
        match self.rx.tick(now, self.auth_deadline) {
            ReceiveTick::Ack(ack) => (route.transmit)(&ack, gip::Delivery::Ordinary)?,
            ReceiveTick::Expired {
                command: command @ (4 | 6),
                received,
                total,
            } if self.request.is_some() || self.security.is_some() => {
                wifi::diagnose::expired(command == 6, false, received, total);
                let stage = if command == 4 { "metadata" } else { "security" };
                eprintln!(
                    "{}: {stage} transfer expired after {received}/{total} bytes received",
                    route.label(&self.name)
                );
            }
            _ => {}
        }
        if let Some(tx) = &mut self.tx {
            match tx.tick(now, self.auth_deadline) {
                Retry::Send => route.send_reliable(tx)?,
                Retry::Expired => {
                    if tx.command() == ENABLE_PADDLES {
                        if self.paddle_input == Some(PaddleInput::Pending) {
                            self.paddle_input = Some(PaddleInput::Unconfirmed);
                        }
                        eprintln!(
                            "{}: paddle request was not acknowledged",
                            route.label(&self.name)
                        );
                    } else if tx.command() == 6 {
                        let (acked, total) = tx.progress();
                        if acked < total {
                            wifi::diagnose::expired(true, true, acked, total);
                            eprintln!(
                                "{}: security message timed out with GIP acknowledgments for {acked}/{total} bytes",
                                route.label(&self.name)
                            );
                        }
                    }
                    self.tx = None;
                }
                Retry::Wait => {}
            }
        }
        if self.auth_deadline.is_some_and(|due| now >= due) {
            if let Some(exchange) = &self.security {
                eprintln!(
                    "{}: waiting for {}",
                    route.label(&self.name),
                    exchange.waiting_for()
                );
            }
            self.fail(route, test, Retirement::SecurityTimeout);
        }
        if let Some(wait) = &mut self.start_request {
            match wait.tick(now) {
                Retry::Send => self.send(route, 5, SYSTEM, &[0])?,
                Retry::Expired if self.protected => {
                    if self.reserved_until.is_none() {
                        self.pad = None;
                    }
                    self.fail(route, test, Retirement::FirstInput);
                }
                Retry::Expired => self.fail(route, test, Retirement::ActiveStatus),
                Retry::Wait => {}
            }
        }
        if let Some((profile, request)) = &mut self.config {
            match request.tick(now) {
                Retry::Wait => {}
                Retry::Send => {
                    let (cmd, payload, _) = profile.layout.configuration().unwrap();
                    self.send(route, cmd, 0, payload)?;
                }
                Retry::Expired => {
                    self.fail(route, test, Retirement::Configuration);
                }
            }
        }
        if let Some(request) = &mut self.request {
            match request.tick_metadata(now, &self.rx) {
                Retry::Wait => {}
                Retry::Send if self.pending_gamepad.is_some() => {
                    self.get_capabilities(route)?;
                }
                Retry::Send => {
                    if route.index == 0 && self.protected {
                        // Restart the protected command stream if the first
                        // identify request was lost during the cipher switch.
                        self.send(route, 5, SYSTEM, &[1])?;
                        self.send(route, 5, SYSTEM, &[0])?;
                    }
                    self.send(route, 4, SYSTEM, &[])?;
                }
                Retry::Expired if self.pending_gamepad.is_some() => {
                    let reason = self
                        .capabilities_error
                        .map_or(Retirement::Capabilities, Retirement::RejectedCapabilities);
                    self.fail(route, test, reason);
                }
                Retry::Expired if self.idle_identify == IdleIdentify::Ready => {
                    // Preserve every normal restart. Try the initial idle
                    // order once more, leaving START to verified metadata.
                    self.idle_identify = IdleIdentify::Disabled;
                    request.wait_for_reply(now);
                    self.identify_while_idle(route)?;
                    session_info!(
                        "{}: retrying protected Identify while idle",
                        route.label(&self.name)
                    );
                }
                Retry::Expired => {
                    let reason = match self.metadata_error {
                        Some(error) => Retirement::RejectedMetadata(error.message()),
                        None => Retirement::Metadata,
                    };
                    self.fail(route, test, reason);
                }
            }
        }
        self.expire_reservation(route, test, now);
        if rumble_enabled && self.next_rumble.is_some_and(|t| now < t) {
            return Ok(());
        }
        let checking_motors = self.tick_check(route, now, rumble_enabled)?;
        let Some(pad) = &mut self.pad else {
            return Ok(());
        };
        if !pad.profile.rumble && pad.wheel.is_none() {
            return Ok(());
        }
        let testing_triggers = route.index == 0 && test.owns(route.id);
        let play = rumble_enabled
            && self.reserved_until.is_none()
            && !checking_motors
            && !testing_triggers;
        let feedback = match pad.feedback(play) {
            Ok(feedback) => feedback,
            Err(error) => return self.recover_input(route, test, error),
        };
        if let Some(w) = &mut pad.wheel {
            for (cmd, payload) in w.tick(now, rumble_enabled) {
                self.send(route, cmd, 0, &payload)?
            }
            return Ok(());
        }
        if checking_motors {
            return Ok(());
        }
        if testing_triggers {
            if !rumble_enabled {
                test.cancel(route.id, &self.name, "rumble disabled");
                self.rumble(route, &stop_rumble())?;
            } else if let Some((label, payload)) = test.next(route.id, now) {
                self.rumble(route, &payload)?;
                println!("{}: trigger test {label}", route.label(&self.name));
            }
        } else if let Some(payload) = feedback {
            self.rumble(route, &payload)?;
        }
        Ok(())
    }
}
#[derive(Default)]
struct Clients(BTreeMap<u8, Client>);
pub const MAX_SLOTS: u8 = 16;

pub enum DeviceTarget {
    Slot(u8),
    Device(Mac),
}

impl DeviceTarget {
    pub fn parse(value: &str) -> Option<Self> {
        // Even an all-decimal 12-character ID always names a saved device.
        if value.len() == 12 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut mac = [0; 6];
            for (i, byte) in mac.iter_mut().enumerate() {
                *byte = u8::from_str_radix(&value[2 * i..2 * i + 2], 16).ok()?;
            }
            return Some(Self::Device(mac));
        }
        let slot = value.parse::<u8>().ok()?;
        (value.len() <= 2
            && value.bytes().all(|b| b.is_ascii_digit())
            && (1..=MAX_SLOTS).contains(&slot))
        .then_some(Self::Slot(slot))
    }

    fn resolve(self, clients: &Clients) -> Option<Mac> {
        match self {
            Self::Slot(slot) => clients
                .0
                .get(&slot)
                .filter(|c| c.connected())
                .map(|c| c.mac),
            Self::Device(mac) => Some(mac),
        }
    }
}

impl Clients {
    fn slot(&self, mac: Mac, reconnects: &Reconnects) -> Option<u8> {
        if let Some(id) = self.existing_slot(mac) {
            return Some(id);
        }
        // Prefer the returning player's slot. Never block a new association
        // when the only free slots belong to disconnected players.
        (1..=MAX_SLOTS)
            .filter(|id| !self.0.contains_key(id))
            .min_by_key(|id| {
                match reconnects
                    .0
                    .iter()
                    .rev()
                    .find(|p| p.slot == *id && p.pad.is_some())
                {
                    Some(p) if p.mac == mac => 0,
                    None => 1,
                    Some(_) => 2,
                }
            })
    }
    fn existing_slot(&self, mac: Mac) -> Option<u8> {
        self.0
            .iter()
            .find_map(|(&id, c)| (c.mac == mac).then_some(id))
    }
    // The two USB readers can enqueue packets out of order. A slot (even
    // with the same MAC) must never inherit packets from an older association.
    fn current(&mut self, id: u8, received: Instant) -> Option<&mut Client> {
        self.0
            .get_mut(&id)
            .filter(|c| received >= c.last_association)
    }
    fn matched(&mut self, id: u8, mac: Mac, received: Instant) -> Option<&mut Client> {
        self.current(id, received).filter(|c| c.mac == mac)
    }
    fn departure(
        &mut self,
        event: Option<Event<'_>>,
        received: Instant,
    ) -> Option<(u8, &'static str)> {
        match event? {
            Event::Lost(id) if self.current(id, received).is_some() => {
                Some((id, "adapter reported link loss"))
            }
            // Unauthenticated management frames cannot end a protected session.
            Event::Disassociate(id, mac)
                if self
                    .matched(id, mac, received)
                    .is_some_and(|c| matches!(c.link, Link::Open { .. })) =>
            {
                Some((id, "wireless disassociation"))
            }
            _ => None,
        }
    }
}
// Keep the last 16 dropped encrypted peers (the radio's slot count). A peer
// can get a different slot on reassociation, so recovery follows its MAC.
#[derive(Default)]
struct Reconnects(VecDeque<DroppedPeer>);
struct PausedPad {
    identity: Identity,
    input_nickname: Option<String>,
    pad: Pad,
    until: Instant,
}

impl PausedPad {
    fn take(ep: &mut Endpoint, now: Instant, grace: Duration) -> Option<Box<Self>> {
        if ep.returning.is_some() {
            return ep.returning.take().filter(|p| now < p.until);
        }
        let identity = ep.identity?;
        let ready = ep.gamepad_ready();
        let mut pad = ep.pad.take()?;
        // Guide or paddle presses can precede the first main report.
        // Keep those devices, but don't reserve a new, silent gamepad.
        let until = match ep.reserved_until {
            Some(until) => until,
            None if ready || pad.last_activity().is_some() => now + grace,
            None => return None,
        };
        if now >= until || pad.profile.layout != metadata::Layout::Gamepad {
            return None;
        }
        pad.neutralize()
            .inspect_err(|e| eprintln!("Releasing gamepad input failed: {e}"))
            .ok()?;
        Some(Box::new(Self {
            identity,
            input_nickname: ep.input_nickname.take(),
            pad,
            until,
        }))
    }

    // Acknowledge Linux effect uploads and erases while disconnected.
    // Discard playback requests so old rumble cannot restart on reconnect.
    fn service(paused: &mut Option<Box<Self>>, now: Instant) {
        if let Some(p) = paused
            && (now >= p.until || p.pad.feedback(false).is_err())
        {
            *paused = None;
        }
    }
}

struct DroppedPeer {
    slot: u8,
    pad: Option<Box<PausedPad>>,
    mac: Mac,
    reset_at: Option<Instant>,
}
impl Reconnects {
    fn take(&mut self, mac: Mac) -> Option<DroppedPeer> {
        let index = self.0.iter().position(|p| p.mac == mac)?;
        self.0.remove(index)
    }
    fn lost(&mut self, mac: Mac, slot: u8, pad: Option<Box<PausedPad>>) {
        self.take(mac);
        if self.0.len() == usize::from(MAX_SLOTS) {
            self.0.pop_front();
        }
        self.0.push_back(DroppedPeer {
            mac,
            slot,
            pad,
            reset_at: None,
        });
    }
    fn confirmation_expired(&mut self, mac: Mac, now: Instant) {
        let Some(peer) = self.0.iter_mut().find(|p| p.mac == mac) else {
            return;
        };
        // Give a fresh association and authentication time to complete. A
        // second confirmation timeout on that attempt exhausts the retry.
        peer.reset_at = Some(if peer.reset_at.is_some() {
            now
        } else {
            now + Duration::from_secs(15)
        });
    }
    fn reset_due(&mut self, clients: &Clients, pair: &Pairing, now: Instant) -> bool {
        for index in 0..self.0.len() {
            let peer = &self.0[index];
            if peer.reset_at.is_none_or(|at| now < at) {
                continue;
            }
            if pair.opened_at.is_some()
                || pair.candidate.is_some()
                || clients.0.values().any(|c| c.mac != peer.mac)
            {
                // Never carry a suppressed reset past another player's session.
                self.0[index].reset_at = None;
                eprintln!("Skipping USB reset while pairing or another controller is active");
                continue;
            }
            // Give the peer's own handshake time to finish. A reset also
            // drops every Linux device held for other returning players.
            if !clients.0.is_empty()
                || self.0.iter().any(|other| {
                    other.mac != peer.mac && other.pad.as_ref().is_some_and(|p| now < p.until)
                })
            {
                continue;
            }
            self.0[index].reset_at = None;
            return true;
        }
        false
    }
}
struct Packet {
    received: Instant,
    data: Vec<u8>,
}

type Inbox = mpsc::Receiver<io::Result<Packet>>;

const ASSOCIATION_INTERVAL: Duration = Duration::from_millis(250);

struct Maintenance {
    worker: worker::Worker<(bool, Option<u8>), io::Result<bool>, u64>,
}

impl Maintenance {
    fn start(bonds: &Bonds, mut saved: Option<channels::Channel>) -> io::Result<Self> {
        let marker = bonds.mute_marker();
        let mut inhibitor = crate::power::Inhibitor::default();
        let worker = worker::Worker::start("xax-maintenance", move |(active, confirmed)| {
            inhibitor.update(active, Instant::now());
            if let (Some(saved), Some(channel)) = (&mut saved, confirmed) {
                saved.remember(channel);
            }
            marker.try_exists()
        })?;
        Ok(Self { worker })
    }

    fn update<R: Wireless>(
        &mut self,
        session: &mut Session<R>,
        now: Instant,
        confirmed: Option<u8>,
    ) -> io::Result<()> {
        let active = session.sample_health(now);
        self.worker
            .submit((active, confirmed), session.bonds.rumble_revision)
    }

    fn poll(&mut self, bonds: &mut Bonds) -> io::Result<()> {
        if let Some((revision, muted)) = self.worker.result(false)?
            && revision == bonds.rumble_revision
        {
            bonds.observe_rumble(muted);
        }
        Ok(())
    }
}

struct Session<'a, R> {
    r: &'a mut R,
    optimizer: Option<channels::Optimizer>,
    passive: Option<channels::Passive>,
    input_timing: Option<crate::status::InputTiming>,
    clients: Clients,
    reconnects: Reconnects,
    archive: diagnostics::Archive,
    pair: Pairing,
    bonds: Bonds,
    read_only: bool,
    trigger_test: TriggerTest,
    #[cfg(test)]
    last_disconnect: Option<String>,
}
impl<'a, R: Wireless> Session<'a, R> {
    fn new(r: &'a mut R, test_triggers: bool, now: Instant, bonds: Bonds) -> Self {
        if test_triggers {
            println!(
                "Trigger test armed. When input is ready, rest a finger on each trigger and tap A to begin."
            );
        }
        let optimizer = (!test_triggers && r.alternatives().next().is_some())
            .then(channels::Optimizer::default);
        Self {
            r,
            optimizer,
            passive: None,
            input_timing: None,
            clients: Clients::default(),
            reconnects: Reconnects::default(),
            archive: diagnostics::Archive::default(),
            trigger_test: TriggerTest::new(test_triggers),
            #[cfg(test)]
            last_disconnect: None,
            pair: Pairing::new(now),
            bonds,
            read_only: false,
        }
    }
    fn poll_timeout(&self, now: Instant) -> Duration {
        self.clients
            .0
            .values()
            .flat_map(|c| c.endpoints.values())
            .filter_map(|ep| ep.audio.as_ref()?.render_deadline())
            .map(|deadline| deadline.saturating_duration_since(now))
            .fold(Duration::from_millis(5), Duration::min)
    }

    fn request_power_off(&mut self) -> io::Result<()> {
        for (&id, client) in &mut self.clients.0 {
            if client.link == Link::Encrypted
                && let Some(packet) = client.power_off()
                && let Err(e) = self.r.gip(id, client.mac, true, &packet)
            {
                if crate::usb::disconnected(&e) {
                    return Err(e);
                }
                eprintln!("Slot {id}: power-off request failed: {e}");
            }
        }
        Ok(())
    }

    fn set_pairing(&mut self, on: bool) -> io::Result<()> {
        self.r.pairing(on)?;
        self.r.led(self.pair.led(self.clients.0.len()))?;
        session_info!("Pairing {}", if on { "open" } else { "closed" });
        Ok(())
    }
    fn start_pairing(&mut self, now: Instant) -> io::Result<()> {
        // Reopening the window supersedes the previous invitation.
        if self.pair.candidate.is_some() {
            self.end_pairing(PairingFeedback::Cancelled)?;
        }
        if self.pair.start(now) {
            // A command can arrive after expiry but before the next tick.
            self.r.reset_pairing(true, None)?;
            // A manual request can interrupt a closed startup scan on an
            // arbitrary channel. Keep active players on their channel.
            if self.clients.0.is_empty() {
                self.r.restore_preferred_channel()?;
            }
            self.set_pairing(true)?;
            wifi::diagnose::milestone(wifi::diagnose::Milestone::Open);
        }
        Ok(())
    }

    fn end_pairing(&mut self, feedback: PairingFeedback) -> io::Result<()> {
        let was_open = self.pair.opened_at.is_some() || self.pair.retry_beacon.is_some();
        let candidate = self.pair.candidate;
        self.pair.close();
        self.pair.finish(feedback);
        self.bonds.cancel_invitation();
        self.r.reset_pairing(false, candidate)?;
        if let Some(mac) = candidate {
            self.disconnect_unpaired(mac, "pairing ended")?;
        }
        if was_open || self.clients.0.is_empty() {
            self.finish_scan()?;
        }
        Ok(())
    }

    // An idle scan can end on a channel the controller never searches.
    // Keep the current channel for active clients and successful invitations.
    fn finish_scan(&mut self) -> io::Result<()> {
        if self.clients.0.is_empty() {
            self.r.restore_preferred_channel()?;
        }
        self.set_pairing(false)
    }

    fn disconnect_unpaired(&mut self, mac: Mac, reason: &'static str) -> io::Result<()> {
        if let Some((&slot, client)) = self.clients.0.iter_mut().find(|(_, c)| c.mac == mac)
            && (client.enrolling.is_some() || !self.bonds.paired().contains_key(&mac))
        {
            client.stop_outputs(slot, self.r);
            // A gamepad can keep trying its old association even while its
            // pairing light flashes. Only power down a verified primary pad.
            if client.gamepad_ready()
                && client
                    .endpoints
                    .get(&0)
                    .and_then(|ep| ep.pad.as_ref())
                    .is_some_and(|pad| pad.profile.layout == metadata::Layout::Gamepad)
                && let Some(packet) = client.power_off()
            {
                if let Err(e) = self.r.power_off_unpaired(slot, mac, &packet) {
                    eprintln!("Slot {slot}: power-off on unpair failed: {e}");
                    self.r.disassociate(mac)?;
                }
            } else {
                self.r.disassociate(mac)?;
            }
            self.remove(slot, reason)?;
        }
        Ok(())
    }

    fn saved_target(&self, value: &str) -> Option<Mac> {
        let mac = DeviceTarget::parse(value)?.resolve(&self.clients)?;
        self.bonds.paired().contains_key(&mac).then_some(mac)
    }

    fn wait_for_pairing(&mut self, now: Instant, peer: UnixStream) -> io::Result<()> {
        if !self.pair.accepts(now) && self.pair.candidate.is_none() {
            self.start_pairing(now)?;
        }
        // Keep at most one nonblocking reply socket, even if callers exit.
        if let Some(previous) = self.pair.waiter.replace(peer) {
            control_socket::reply(
                previous,
                Err(io::Error::other(
                    "Another command is now waiting for pairing.",
                )),
            );
        }
        if let Some((action, seconds)) = self.pair.retry(now)
            && let Some(waiter) = &mut self.pair.waiter
        {
            let _ = writeln!(waiter, "INFO {}", action.prompt(seconds));
        }
        self.report_approval();
        Ok(())
    }

    fn adapter_command(&mut self, request: &str, now: Instant, peer: impl Write) -> io::Result<()> {
        let result = match request {
            _ if self.read_only
                && !matches!(
                    request,
                    "paired" | "controllers" | "test-triggers" | "rumble on" | "rumble off"
                )
                && !matches!(
                    request.split_once(' '),
                    Some((
                        "approve" | "deny" | "chatpad" | "identify" | "test-rumble" | "power-off",
                        _
                    ))
                ) =>
            {
                Err(io::Error::other(
                    "--saved is read-only. Use xax wifi on for pairing and profile changes",
                ))
            }
            "pair" => {
                self.start_pairing(now)?;
                Ok("Pairing open. Hold the device's pairing button. Use xax status --watch for progress or xax pair --stop to cancel.".into())
            }
            "pair --stop" => {
                // Saving the bond consumes the invitation before protected
                // discovery completes. Stop waiting without evicting that device.
                if self.pair.opened_at.is_some() || self.pair.candidate.is_some() {
                    self.end_pairing(PairingFeedback::Cancelled)?;
                    Ok("Pairing stopped.".into())
                } else {
                    Ok("Pairing already stopped.".into())
                }
            }
            "controllers" => {
                serde_json::to_string(&self.controllers(now)).map_err(io::Error::other)
            }
            "paired" => {
                let mut devices = Vec::new();
                for (&slot, client) in &self.clients.0 {
                    if let Some(prompt) = &client.approval {
                        devices.push(format!("Slot {slot}  {}", prompt.info.instructions("")));
                    }
                }
                for device in self.paired_devices() {
                    let state = match device.state {
                        PairedState::Connected(id) => format!("slot {id}"),
                        PairedState::Pending => "pending".into(),
                        PairedState::Offline => "offline".into(),
                    };
                    let name =
                        device_name::display(&device.name, device.nickname.as_deref(), usize::MAX);
                    let rumble = if device.rumble { "on" } else { "off" };
                    let awake = if device.accessory_keep_awake == Some(true) {
                        "on"
                    } else {
                        "off"
                    };
                    let trust = if let Some(enabled) = device.chatpad {
                        let chatpad = if enabled { "on" } else { "off" };
                        format!("  ·  {UNCERTIFIED_DEVICE}  ·  Chatpad {chatpad}")
                    } else {
                        String::new()
                    };
                    devices.push(format!(
                        "{}  {state:8}  {name}  ·  Rumble {rumble}{trust}  ·  Keep awake during accessory use ({awake})",
                        crate::hex(&device.id)
                    ));
                }
                Ok(if devices.is_empty() {
                    "No paired devices.".into()
                } else {
                    devices.join("\n")
                })
            }
            "test-triggers" if !self.bonds.global_rumble => {
                Err(io::Error::other("global rumble is disabled"))
            }
            "test-triggers" => self.trigger_test.arm(now),
            "rumble on" | "rumble off" => {
                let enabled = request == "rumble on";
                self.bonds
                    .set_global_rumble(enabled)
                    .map(|()| format!("Global {request}."))
            }
            _ if let Some((action @ ("approve" | "deny"), code)) = request.split_once(' ') => {
                self.decide(code, action == "approve", now)
            }
            _ if let Some((target, state @ ("on" | "off"))) = request
                .strip_prefix("chatpad ")
                .and_then(|s| s.split_once(' '))
                && let Some(mac) = self.saved_target(target) =>
            {
                self.set_chatpad(mac, state == "on")
            }
            _ if let Some(target) = request.strip_prefix("identify ") => {
                self.gamepad_action(target, GamepadAction::Identify, now)
            }
            _ if let Some(target) = request.strip_prefix("test-rumble ") => {
                self.gamepad_action(target, GamepadAction::TestRumble, now)
            }
            _ if let Some(target) = request.strip_prefix("power-off ") => {
                self.gamepad_action(target, GamepadAction::PowerOff, now)
            }
            _ if let Some((setting @ ("rumble" | "keep-awake"), args)) =
                request.split_once(' ')
                && let Some((target, state @ ("on" | "off"))) = args.split_once(' ')
                && let Some(mac) = self.saved_target(target) =>
            {
                let enabled = state == "on";
                let (label, result) = if setting == "rumble" {
                    ("Rumble", self.bonds.set_rumble(mac, enabled))
                } else {
                    (
                        "Keep awake during accessory use",
                        self.bonds.set_keep_awake(mac, enabled),
                    )
                };
                result.map(|()| format!("{label} {state} for {}.", crate::hex(&mac)))
            }
            _ if let Some((target, name)) = request
                .strip_prefix("rename ")
                .and_then(|s| s.split_once(' '))
                && let Some(mac) = self.saved_target(target) =>
            {
                let result = self.bonds.rename(mac, (name != "--clear").then_some(name));
                // Use the committed value even if the directory sync failed.
                if let Some(client) = self
                    .clients
                    .0
                    .values_mut()
                    .find(|c| c.mac == mac && c.link == Link::Encrypted)
                    && let Some(ep) = client.endpoints.get_mut(&0)
                {
                    ep.set_nickname(self.bonds.nickname(mac));
                }
                result.map(|()| {
                    format!(
                        "Updated nickname for {}. Linux input name applies on reconnect.",
                        crate::hex(&mac)
                    )
                })
            }
            _ if let Some(value) = request.strip_prefix("unpair ")
                && let Some(mac) = self.saved_target(value) =>
            {
                let result = self.bonds.forget(mac);
                // A directory sync error can follow a successful rename.
                if !self.bonds.admits(mac, now) {
                    self.archive.take(mac);
                    self.reconnects.take(mac);
                    if self.pair.last_paired == Some(mac) {
                        self.pair.last_paired = None;
                        self.pair.feedback = None;
                    }
                    let cleanup = if self.pair.candidate == Some(mac) {
                        self.end_pairing(PairingFeedback::Cancelled)
                    } else {
                        self.disconnect_unpaired(mac, "unpaired")
                    };
                    // Teardown can itself finish an outstanding radio trial.
                    self.r.forget(mac);
                    cleanup?;
                }
                result.map(|()| format!("Unpaired {}", crate::hex(&mac)))
            }
            _ if request.starts_with("unpair ")
                || request.starts_with("rename ")
                || request.starts_with("chatpad ")
                || request.starts_with("keep-awake ")
                || request.starts_with("rumble ") =>
            {
                Err(io::Error::other(
                    "use a connected slot (1–16) or a saved device ID from xax paired",
                ))
            }
            _ => Err(io::Error::other("invalid adapter command")),
        };
        control_socket::reply(peer, result);
        Ok(())
    }

    fn sample_health(&mut self, now: Instant) -> bool {
        let channel = self.r.channel();
        for (&slot, client) in &mut self.clients.0 {
            if let Some(window) = client.sample_health(now, channel)
                && let Some(passive) = &mut self.passive
            {
                let eligible = self.pair.opened_at.is_none()
                    && self.pair.candidate.is_none()
                    && client.input_ready()
                    && client.retirement().is_none();
                passive.observe(slot, client.associated, eligible.then_some(window), now);
            }
        }
        self.clients
            .0
            .values()
            .flat_map(|client| client.endpoints.values())
            .filter_map(|ep| ep.pad.as_ref())
            .any(|pad| pad.active(now))
    }

    fn service(
        &mut self,
        control: Option<&mut control_socket::Server>,
        status: Option<&mut crate::status::Server>,
        now: Instant,
    ) -> io::Result<()> {
        if let Some(server) = control
            && let Ok(Some((peer, request))) = server.poll(now)
        {
            // Recheck before a command that can start the motors. Read-only
            // tray refreshes use the same periodic sample as live status.
            if request == "test-triggers"
                || request.starts_with("test-rumble ")
                || request.starts_with("identify ")
            {
                self.bonds.refresh_global_rumble();
            }
            if matches!(request.as_str(), "diagnostic-radio" | "diagnostic-sample") {
                // The observer needs the current BSSID to filter in the
                // kernel. Never expose it through public status or logs.
                let response = if control_socket::peer_uid(&peer).is_ok_and(|uid| uid.is_root()) {
                    if request == "diagnostic-sample" {
                        let scan = self
                            .pair
                            .next_scan
                            .map(|_| self.pair.until.saturating_duration_since(now));
                        wifi::diagnose::telemetry(
                            self.r.bssid(),
                            self.snapshot(now),
                            self.r.usb_boot(),
                            scan,
                        )
                    } else {
                        serde_json::to_string(&(self.r.bssid(), self.r.channel()))
                            .map_err(io::Error::other)
                    }
                } else {
                    Err(io::ErrorKind::PermissionDenied.into())
                };
                control_socket::reply(peer, response);
            } else if request == "pair --wait" && !self.read_only {
                self.wait_for_pairing(now, peer)?;
            } else {
                self.adapter_command(&request, now, peer)?;
            }
        }
        if let Some(server) = status {
            server.poll(now, || self.snapshot(now));
        }
        self.poll_approvals(now);
        Ok(())
    }

    // A Wi-Fi reassociation after an early departure needs a different
    // reply on the air, but goes through exactly the same admission checks.
    fn accept_association(
        &mut self,
        mac: Mac,
        received: Instant,
        now: Instant,
        respond: impl FnOnce(&mut R, u8, Mac) -> io::Result<bool>,
    ) -> io::Result<()> {
        if !self.bonds.admits(mac, now) {
            return Ok(());
        }
        if let Some(id) = self.clients.slot(mac, &self.reconnects) {
            if self.clients.0.get(&id).is_some_and(|c| {
                !matches!(c.link, Link::Open { .. })
                    || received.saturating_duration_since(c.last_association) < ASSOCIATION_INTERVAL
            }) {
                return Ok(());
            }
            if !respond(self.r, id, mac)? {
                return Ok(());
            }
            self.pair.activity(now);
            self.clients
                .0
                .entry(id)
                // A fresh association restarts discovery, even for the
                // same Hello. Keep the original authentication deadline.
                .and_modify(|client| client.endpoints.clear())
                .or_insert_with(|| {
                    let mut client = Client::new(mac, Link::open(now));
                    client.history = self.archive.associate(id, mac, now);
                    client
                })
                .last_association = received;
            wifi::diagnose::associated();
            self.r.led(self.pair.led(self.clients.0.len()))?;
            session_info!("Slot {id}.0: wireless device associated");
        }
        Ok(())
    }

    fn handle(&mut self, event: Option<Event<'_>>, received: Instant) -> io::Result<()> {
        let now = Instant::now();
        match event {
            Some(Event::Button) if !self.read_only => {
                println!("Adapter pairing button pressed");
                self.start_pairing(received)?;
            }
            // The request must belong to this window and still be valid at dispatch.
            Some(Event::Pair(mac)) if self.pair.accepts(received) && now < self.pair.until => {
                if !self.r.pair(mac)? {
                    return Ok(());
                }
                self.pair.verify(mac, self.bonds.invite(mac, now));
                wifi::diagnose::milestone(wifi::diagnose::Milestone::Invited);
                session_info!("Pairing reply submitted. Waiting for the controller to associate.");
                self.set_pairing(false)?;
            }
            Some(Event::Associate(mac)) => {
                self.accept_association(mac, received, now, R::associate)?;
            }
            Some(Event::Gip(id, mac, protected, bytes, signal, pn)) => {
                let Some(client) = self.clients.matched(id, mac, received) else {
                    return Ok(());
                };
                let secure = client.link == Link::Encrypted;
                if protected != secure || (secure && !client.fresh(pn)) {
                    return Ok(());
                }
                self.r.received(id, received, bytes)?;
                self.pair.activity(now);
                client
                    .rx_stats
                    .received(client.associated, received, signal);
                // Only the invited peer completing protected discovery counts.
                let verifying = self.pair.candidate == Some(mac)
                    && now < self.pair.until
                    && secure
                    && !client.connected();
                client.receive(
                    id,
                    bytes,
                    &|data, delivery| self.r.submit_gip(id, mac, secure, data, delivery),
                    &mut self.trigger_test,
                )?;
                if let Some(reason) = client.retirement() {
                    return self.retire(id, reason);
                }
                if secure {
                    client.observe_recovery();
                    // Both startup and reconnect scans end when the pad is ready.
                    // A manual pairing window still belongs to the user.
                    if self.pair.next_scan.is_some()
                        && self.pair.opened_at.is_none()
                        && client.gamepad_ready()
                    {
                        self.pair.close();
                    }
                }
                if verifying && client.connected() {
                    self.pair.finish(PairingFeedback::Paired {
                        slot: id,
                        name: client.endpoints[&0].name.clone(),
                    });
                }
                if let Some((key, sequence, bond)) =
                    client.endpoints.get_mut(&0).and_then(|ep| ep.key.take())
                {
                    let previous = self.bonds.credential(mac);
                    let at = Instant::now();
                    let authorized = if self.pair.candidate == Some(mac)
                        && self.bonds.needs_approval(mac, bond, at)
                    {
                        // Finish the time-sensitive encrypted handshake. This
                        // candidate has no permission to activate any endpoint.
                        client.enrolling = Some(bond);
                        client.chatpad = None;
                        Ok(true)
                    } else {
                        self.bonds.authorize(mac, bond, at)
                    };
                    // A replacement credential must never inherit an input device,
                    // even if the directory sync failed after the file was replaced.
                    if previous != self.bonds.credential(mac) {
                        client.history = Default::default();
                        self.reconnects.take(mac);
                    }
                    if self.pair.candidate == Some(mac) && !matches!(authorized, Ok(true)) {
                        self.bonds.cancel_invitation();
                    }
                    use wifi::diagnose::{Milestone, milestone};
                    match authorized {
                        Ok(true)
                            if self.pair.candidate == Some(mac) && client.enrolling.is_none() =>
                        {
                            milestone(if previous == Some(bond) {
                                Milestone::AlreadySaved
                            } else {
                                Milestone::Saved
                            });
                        }
                        Ok(true) => (),
                        Ok(false) => {
                            milestone(Milestone::CredentialRejected);
                            return self.remove(id, "untrusted controller credential");
                        }
                        Err(e) => {
                            wifi::diagnose::save_failed(&e);
                            eprintln!("Slot {id}: could not persist pairing: {e}");
                            return self.remove(id, "pairing failed");
                        }
                    }
                    let pn = match initial_pn(bond, SystemTime::now()) {
                        Ok(pn) => pn,
                        Err(e) => {
                            eprintln!("Slot {id}: {e}");
                            return self.remove(id, "invalid packet number");
                        }
                    };
                    self.r
                        .gip(id, mac, false, &security_complete(0, sequence))?;
                    self.r.install_key(id, &key, pn)?;
                    wifi::diagnose::installed();

                    client.link = Link::key_installed(sequence, Instant::now());
                }
                if secure && (client.enrolling.is_some() || client.chatpad.is_none()) {
                    self.check_approval(id, now)?;
                }
            }
            Some(Event::Encrypt(id, mac)) => {
                if let Some(client) = self.clients.matched(id, mac, received)
                    && client.link.accepts_confirmation(now)
                {
                    if !self.r.enable_encryption(id, mac)? {
                        return Ok(());
                    }
                    let first = matches!(client.link, Link::KeyInstalled { .. });
                    client.link = Link::Encrypted;
                    if first {
                        wifi::diagnose::confirmed();
                        let returning = if client.enrolling.is_some() {
                            None
                        } else {
                            if let Some(saved) = self.bonds.paired().get(&mac)
                                && saved.bond.issuer == crate::trust::Issuer::Unknown
                            {
                                client.chatpad = saved.chatpad;
                            }
                            // uinput names are fixed at creation and include the slot.
                            self.reconnects
                                .take(mac)
                                .filter(|peer| peer.slot == id)
                                .and_then(|peer| peer.pad)
                        };
                        if let Some(ep) = client.endpoints.get_mut(&0) {
                            let pause = ep.audio.is_none();
                            // Stay active on extended v2 gamepads. STOP can cause
                            // disassociation and active firmware can ignore Identify.
                            // Unknown issuers still require protected metadata, even
                            // after a previous user approval.
                            let pending_gamepad = ep.pending_gamepad.filter(|_| {
                                ep.auth_version == Some(2)
                                    && client.enrolling.is_none()
                                    && self.bonds.credential(mac).is_some_and(|b| {
                                        b.issuer == crate::trust::Issuer::Microsoft
                                    })
                            });
                            // Drop all cleartext fragments and pending commands.
                            *ep = Endpoint {
                                returning,
                                identity: ep.identity,
                                auth_version: ep.auth_version,
                                idle_identify: if ep.gamepad_layout && ep.auth_version == Some(1) {
                                    IdleIdentify::AwaitingPoll
                                } else {
                                    IdleIdentify::Disabled
                                },
                                gamepad_layout: pending_gamepad.is_some(),
                                pending_gamepad,
                                messages: if pending_gamepad.is_some() {
                                    std::mem::take(&mut ep.messages)
                                } else {
                                    Default::default()
                                },
                                system_sequence: ep.system_sequence,
                                name: std::mem::take(&mut ep.name),
                                protected: true,
                                request: Some(RequestTimer::new(now)),
                                #[cfg(test)]
                                record_input: ep.record_input,
                                ..Endpoint::default()
                            };
                            if client.enrolling.is_none() {
                                ep.set_nickname(self.bonds.nickname(mac));
                            }
                            let route = Route {
                                id,
                                index: 0,
                                transmit: &|data, delivery| {
                                    self.r.submit_gip(id, mac, true, data, delivery)
                                },
                            };
                            if pending_gamepad.is_some() {
                                session_info!(
                                    "{}: requesting protected gamepad capabilities",
                                    route.label(&ep.name)
                                );
                                ep.get_capabilities(&route)?;
                            } else {
                                session_info!(
                                    "{}: submitted encryption reply, awaiting protected metadata",
                                    route.label(&ep.name)
                                );
                                // A reconnect can leave reporting active. Pause it
                                // before identifying, then START after validation.
                                if pause {
                                    ep.identify_while_idle(&route)?;
                                } else {
                                    ep.send(&route, 4, SYSTEM, &[])?;
                                }
                            }
                        }
                    }
                }
            }
            other => {
                if let Some((id, reason)) = self.clients.departure(other, received) {
                    wifi::diagnose::departure();
                    self.signal_lost(id, reason, now)?;
                }
            }
        }
        Ok(())
    }
    fn retire(&mut self, id: u8, reason: Retirement) -> io::Result<()> {
        // A saved pad can keep polling a dead association after failed
        // discovery or authentication. A real power-off needs no reply.
        let client = &self.clients.0[&id];
        let mut message = reason.message(client.link == Link::Encrypted);
        if matches!(client.link, Link::Open { .. }) {
            let mut reconnect = matches!(
                reason,
                Retirement::Metadata | Retirement::SecurityTimeout | Retirement::SecurityFailed
            );
            if reason == Retirement::Metadata {
                message = self.r.identify_timeout(id).unwrap_or(message);
            } else if reason == Retirement::OpenTimeout
                && let Some(status) = self.r.discovery_status(id)
            {
                // A repeat association inherits this outer deadline. Expiry
                // cannot count as a failed Identify delivery attempt.
                message = match client.endpoints.get(&0) {
                    Some(ep) if ep.auth_deadline.is_some() => message,
                    Some(ep) if ep.start_request.is_some() => {
                        Retirement::ActiveStatus.message(false)
                    }
                    Some(ep) if ep.identity.is_some() => Retirement::Metadata.message(false),
                    _ => {
                        reconnect = status.stalled;
                        status.before_hello
                    }
                };
            }
            if reconnect && self.bonds.paired().contains_key(&client.mac) {
                self.r.disassociate(client.mac)?;
            }
        }
        self.link_lost(id, message)
    }
    fn link_lost(&mut self, id: u8, reason: &'static str) -> io::Result<()> {
        if let Some(client) = self.clients.0.get_mut(&id)
            && client.link == Link::Encrypted
        {
            let retirement = client.retirement();
            if !matches!(
                retirement,
                None | Some(Retirement::Reset | Retirement::InactiveStatus)
            ) {
                self.r.disassociate(client.mac)?;
            }
            let pad = client
                .endpoints
                .get_mut(&0)
                .and_then(|ep| PausedPad::take(ep, Instant::now(), gamepads::GRACE));
            if retirement.is_none() || pad.is_some() {
                self.reconnects.lost(client.mac, id, pad);
            }
        }
        self.remove(id, reason)
    }
    fn remove(&mut self, id: u8, reason: &'static str) -> io::Result<()> {
        if let Some(client) = self.clients.0.remove(&id) {
            let now = Instant::now();
            let message = format!("{}: disconnected ({reason})", client.label(id));
            println!("{message}");
            #[cfg(test)]
            {
                self.last_disconnect = Some(message);
            }
            self.trigger_test.cancel(
                id,
                client.endpoints.get(&0).map_or("", |ep| ep.name.as_str()),
                reason,
            );
            self.r.remove(id)?;
            // A handshake can outlast a scan interval. Give the controller
            // time to reassociate on this channel before the next scan.
            if self.clients.0.is_empty() {
                self.pair.activity(Instant::now());
            }
            let mac = client.mac;
            let rejected = matches!(client.retirement(), Some(Retirement::RejectedMetadata(_)))
                || client.approval.is_some() && client.enrolling.is_some();
            let saved = self.bonds.paired().contains_key(&mac);
            // Authorization consumes the invitation before the controller
            // confirms encryption. A lost link at this point can reconnect
            // with the saved credential for the rest of verification.
            let retry_saved = saved
                && !matches!(client.link, Link::Open { .. })
                && client.enrolling.is_none()
                && !client.connected()
                && client.retirement().is_none();
            if saved {
                self.archive
                    .store(id, client, self.r.channel(), reason, now);
            }
            if self.pair.candidate == Some(mac) && (rejected || !self.bonds.invited(mac, now)) {
                if retry_saved && now < self.pair.until {
                    // Keep the waiter and deadline, never renew permission
                    // to replace a credential or admit a second controller.
                    self.pair
                        .progress("Pairing saved. Waiting for the controller to reconnect.");
                } else {
                    self.bonds.cancel_invitation();
                    self.pair.finish(if now >= self.pair.until {
                        PairingFeedback::TimedOut
                    } else {
                        PairingFeedback::Failed
                    });
                }
                if self.clients.0.is_empty() {
                    return self.finish_scan();
                }
            }
            self.r.led(self.pair.led(self.clients.0.len()))?;
        }
        Ok(())
    }
    fn tick(&mut self) -> io::Result<()> {
        match self.pair.tick(Instant::now(), &self.clients) {
            Tick::Close => {
                self.r.reset_pairing(false, None)?;
                self.finish_scan()?;
            }
            Tick::VerificationExpired => self.end_pairing(PairingFeedback::TimedOut)?,
            Tick::Scan => {
                self.r.next_channel(self.pair.opened_at.is_some())?;
                self.pair.scan_complete(Instant::now());
            }
            Tick::Idle => {}
        }
        let mut expired = Vec::new();
        let now = Instant::now();
        for peer in &mut self.reconnects.0 {
            PausedPad::service(&mut peer.pad, now);
        }
        for (&id, client) in &mut self.clients.0 {
            match client.link.poll_confirmation(now) {
                Confirmation::Repeat(sequence) => {
                    self.r
                        .gip(id, client.mac, false, &security_complete(0, sequence))?;
                }
                Confirmation::Expired => expired.push(id),
                Confirmation::Wait => {}
            }
        }
        for id in expired {
            let mac = self.clients.0[&id].mac;
            eprintln!(
                "{}: encryption exchange timed out, requesting fresh association",
                self.clients.0[&id].label(id)
            );
            // The controller can still think it is associated after a warm
            // restart. Only a previously lost link can arm adapter recovery.
            self.reconnects.confirmation_expired(mac, now);
            self.r.disassociate(mac)?;
            self.remove(
                id,
                "timed out before Xax could confirm encryption reply submission",
            )?;
        }
        let mut abandoned = Vec::new();
        for (&id, client) in &mut self.clients.0 {
            if matches!(client.link, Link::Open { deadline } if now >= deadline) {
                abandoned.push((id, Retirement::OpenTimeout));
                continue;
            }
            let mac = client.mac;
            let secure = client.link == Link::Encrypted;
            client.tick(
                id,
                &|data, delivery| self.r.submit_gip(id, mac, secure, data, delivery),
                &mut self.trigger_test,
                &self.bonds,
            )?;
            if let Some(reason) = client.retirement() {
                abandoned.push((id, reason));
            }
        }
        for (id, reason) in abandoned {
            self.retire(id, reason)?;
        }
        Ok(())
    }
}

impl Session<'_, Radio<'_>> {
    fn start_usb(&mut self, hint: Option<u8>) -> io::Result<()> {
        let confirmed = match hint {
            Some(channel) if !self.bonds.paired().is_empty() => self.r.start_channel(channel)?,
            _ => false,
        };
        self.set_pairing(false)?;
        if confirmed {
            self.pair
                .reconnect_scan(Instant::now(), ReconnectChannel::Confirmed);
        }
        Ok(())
    }

    fn confirm_usb_channel(&mut self) -> Option<u8> {
        if !self.clients.0.values().any(Client::input_ready) {
            return None;
        }
        self.r.confirm_channel();
        Some(self.r.channel())
    }

    // Never wait to fill a batch. Give queued input a turn before polling
    // feedback for every pad, but yield to timers and audio even under load.
    fn dispatch(&mut self, first: Packet, rx: &Inbox, deadline: Instant) -> io::Result<()> {
        for packet in std::iter::once(Ok(first))
            .chain(rx.try_iter())
            .take(MAX_SLOTS.into())
        {
            let packet = packet?;
            let event = wire::decode(&packet.data, self.r.mac);
            let input = matches!(event, Some(Event::Gip(_, _, true, [0x20, 0, ..], ..)));
            self.handle(event, packet.received)?;
            if !input || Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn event(&mut self, data: &[u8]) -> io::Result<()> {
        self.handle(wire::decode(data, self.r.mac), Instant::now())
    }

    fn power_off_clients(&mut self, rx: &Inbox) -> io::Result<()> {
        self.request_power_off()?;
        // Consume departures before removing keys, without admitting new clients.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.clients.0.is_empty() && Instant::now() < deadline {
            let Ok(packet) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            let packet = packet?;
            let event = wire::decode(&packet.data, self.r.mac);
            if let Some((id, _)) = self.clients.departure(event, packet.received) {
                self.link_lost(id, "system suspend")?;
            }
        }
        Ok(())
    }
}
// Retry only reads. Replaying a write could send the same radio command twice.
fn read_endpoint<T>(
    ep: u8,
    length: usize,
    mut read: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    const MAX_RETRIES: u32 = 4;
    let mut retries = 0;
    loop {
        match read() {
            Err(e) if e.raw_os_error() == Some(nix::libc::ENOMEM) && retries < MAX_RETRIES => {
                if retries == 0 {
                    eprintln!("USB bulk IN {ep:#04x} ({length} bytes): {e}, retrying");
                }
                thread::sleep(Duration::from_millis(5 << retries));
                retries += 1;
            }
            Ok(bytes) => {
                if retries > 0 {
                    eprintln!("USB bulk IN {ep:#04x} recovered after {retries} retries");
                }
                return Ok(bytes);
            }
            Err(e) => {
                if !matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) {
                    eprintln!(
                        "USB bulk IN {ep:#04x} ({length} bytes) failed after {retries} retries: {e}"
                    );
                }
                return Err(e);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Stopped,
    Suspend,
    Reset,
}

pub fn run(
    usb: &dyn Transfers,
    r: &mut Radio,
    bonds: Bonds,
    stop: &AtomicBool,
    test_triggers: bool,
    port: Option<&str>,
    mut sleep_requested: impl FnMut() -> bool,
) -> io::Result<SessionEnd> {
    let now = Instant::now();
    let mut session = Session::new(r, test_triggers, now, bonds);
    let mut status = port.and_then(|port| {
        crate::status::Server::bind(port)
            .inspect_err(|e| eprintln!("Status unavailable on {port}: {e}"))
            .ok()
    });
    let mut control = port.and_then(|port| {
        control_socket::adapter(port)
            .and_then(control_socket::Server::new)
            .inspect_err(|e| eprintln!("Adapter controls unavailable on {port}: {e}"))
            .ok()
    });
    let saved = (!test_triggers).then(|| channels::Channel::load(&session.bonds, session.r.mac));
    session.start_usb(saved.as_ref().and_then(|s| s.last))?;
    if port.is_some() {
        session.resume_gamepads(session.r.mac);
    }
    let done = AtomicBool::new(false);
    let result = thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(128);
        for ep in [InputEndpoint::Wlan, InputEndpoint::Command] {
            let tx = tx.clone();
            let done = &done;
            scope.spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    match read_endpoint(ep as u8, ep.capacity(), || usb.receive(ep, 200)) {
                        Ok(packet) if packet.is_empty() => {}
                        Ok(data) => {
                            let packet = Packet {
                                received: Instant::now(),
                                data,
                            };
                            if tx.send(Ok(packet)).is_err() {
                                break;
                            }
                        }
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                }
            });
        }
        drop(tx);
        let result = (|| {
            let mut maintenance = Maintenance::start(&session.bonds, saved)?;
            let mut check_sleep = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                if Instant::now() >= check_sleep {
                    if sleep_requested() {
                        session.power_off_clients(&rx)?;
                        return Ok(SessionEnd::Suspend);
                    }
                    let now = Instant::now();
                    let confirmed = if test_triggers {
                        None
                    } else {
                        session.confirm_usb_channel()
                    };
                    maintenance.update(&mut session, now, confirmed)?;
                    check_sleep = now + crate::power::POLL;
                }
                let now = Instant::now();
                let timeout = session.poll_timeout(now);
                match rx.recv_timeout(timeout) {
                    Ok(packet) => session.dispatch(packet?, &rx, now + timeout)?,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(_) => return Err(io::Error::other("USB readers stopped")),
                }
                maintenance.poll(&mut session.bonds)?;
                session.tick()?;
                let now = Instant::now();
                session.service(control.as_mut(), status.as_mut(), now)?;
                if session
                    .reconnects
                    .reset_due(&session.clients, &session.pair, now)
                {
                    return Ok(SessionEnd::Reset);
                }
            }
            Ok(SessionEnd::Stopped)
        })();
        if let Some(peer) = session.pair.waiter.take() {
            control_socket::reply(
                peer,
                Err(io::Error::other("Adapter session ended during pairing.")),
            );
        }
        done.store(true, Ordering::Relaxed);
        drop(rx);
        if !matches!(result, Ok(SessionEnd::Suspend))
            && !result.as_ref().is_err_and(crate::usb::disconnected)
        {
            for (&id, client) in &mut session.clients.0 {
                client.stop_outputs(id, session.r);
            }
        }
        // Release held controls before waiting for pending USB reads to end.
        if port.is_some() {
            session.park_gamepads(session.r.mac, gamepads::GRACE);
        }
        result
    });
    if !result.as_ref().is_err_and(crate::usb::disconnected) {
        for &id in session.clients.0.keys() {
            let _ = session.r.remove(id);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_usb_reuses_only_a_calibrated_channel_for_saved_controllers() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mac = [2; 6];
            for (paired, hint) in [(false, Some(44)), (true, None), (true, Some(52))] {
                let now = Instant::now();
                let bonds = Bonds::fixture(paired.then_some(mac));
                let mut s = Session::new(radio, false, now, bonds);
                s.start_usb(hint)?;
                assert_eq!(s.r.channel(), 36);
                assert_eq!(s.pair.next_scan, Some(now + Duration::from_secs(2)));
                assert!(!s.pair.accepts(now));
            }

            let now = Instant::now();
            let mut s = Session::new(radio, false, now, Bonds::fixture([mac]));
            writes.try_iter().for_each(drop);
            s.start_usb(Some(44))?;
            assert_eq!(s.r.channel(), 44);
            assert!(s.pair.next_scan.unwrap() >= now + Pairing::FIRST_DWELL);
            assert!(!s.pair.accepts(now));
            let packets: Vec<_> = writes.try_iter().collect();
            let beacons: Vec<_> = packets
                .iter()
                .filter(|p| p[4..8] == 0x41c000u32.to_le_bytes())
                .map(|p| (p[74], p[78]))
                .collect();
            assert_eq!(beacons, [(0, 44)]);
            s.pair.next_scan = Some(Instant::now());
            s.tick()?;
            assert_eq!(s.r.channel(), 48);
            assert_eq!(s.confirm_usb_channel(), None);
            s.pair.until = Instant::now();
            s.tick()?;
            assert_eq!(s.r.channel(), 44);
            assert!(!s.pair.accepts(Instant::now()));
            Ok(())
        })
    }

    #[test]
    fn direct_usb_saves_a_new_preference_only_after_encrypted_input() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let mac = [2; 6];
            let mut salt = [0; 8];
            openssl::rand::rand_bytes(&mut salt)?;
            let dir = std::env::temp_dir().join(format!("xax-usb-{}", crate::hex(&salt)));
            let now = Instant::now();
            let mut bonds = Bonds::load(&dir, radio.mac)?;
            bonds.invite(mac, now);
            assert!(bonds.authorize(mac, Bonds::fixture([mac]).credential(mac).unwrap(), now)?);
            let saved = channels::Channel::load(&bonds, radio.mac);
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, now, bonds);
            s.start_usb(saved.last)?;
            s.r.next_channel(false)?;
            s.event(&pkt(0, &[]))?;
            assert_eq!(s.confirm_usb_channel(), None);
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            let client = s.clients.0.get_mut(&1).unwrap();
            client.link = Link::Encrypted;
            client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
            assert_eq!(s.confirm_usb_channel(), None);
            s.event(&pkt(0x4188, &gip::packet(0x20, 0, 1, &[0; 14])))?;
            let confirmed = s.confirm_usb_channel();
            assert_eq!(confirmed, Some(40));
            let mut maintenance = Maintenance::start(&s.bonds, Some(saved))?;
            maintenance.update(&mut s, Instant::now(), confirmed)?;
            drop(maintenance);
            assert_eq!(channels::Channel::load(&s.bonds, s.r.mac).last, confirmed);
            assert_eq!(Bonds::load(&dir, s.r.mac)?.paired().len(), 1);
            s.clients.0.clear();
            s.r.next_channel(false)?;
            s.finish_scan()?;
            assert_eq!(s.r.channel(), 40);
            std::fs::remove_dir_all(dir)
        })
    }

    #[test]
    fn direct_usb_optimizes_after_repeated_authenticated_losses_and_keeps_pairing_closed()
    -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mac = [2; 6];
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([mac]));
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            let input = pkt(0x4188, &gip::packet(0x20, 0, 1, &[0; 14]));
            let lost = [0, 0, 0xe0, 8, 1, 0, 0, 0, 0];
            writes.try_iter().for_each(drop);
            assert!(s.r.tune(52, false).is_err());
            for _ in 0..2 {
                s.event(&pkt(0, &[]))?;
                s.event(&lost)?;
            }
            for attempt in 0..3 {
                s.event(&pkt(0, &[]))?;
                let client = s.clients.0.get_mut(&1).unwrap();
                client.link = Link::Encrypted;
                client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
                s.event(&input)?;
                assert!(s.clients.0[&1].input_ready());
                assert!(s.pair.next_scan.is_none());
                if attempt == 2 {
                    break;
                }
                assert_eq!(s.r.channel(), 36);
                s.event(&lost)?;
            }
            assert_eq!(s.r.channel(), 40);
            assert!(!s.pair.accepts(Instant::now()));
            let packets: Vec<_> = writes.try_iter().collect();
            let tunes: Vec<_> = packets
                .iter()
                .filter(|p| p[2..4] == [0xe0, 0x51])
                .map(|p| p[4])
                .collect();
            assert_eq!(tunes, [40]);
            let beacon = packets
                .iter()
                .find(|p| p[4..8] == 0x41c000u32.to_le_bytes())
                .unwrap();
            assert_eq!((beacon[74], beacon[78]), (0, 40));
            Ok(())
        })
    }

    #[test]
    fn idle_scan_restores_calibrated_channel_and_closed_beacon_once() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            for pairing in [false, true] {
                if pairing {
                    s.event(&[0, 0, 0x40, 8, 0, 0, 0, 0])?;
                }
                writes.try_iter().for_each(drop);
                // End the scan far from channel 36.
                for _ in 0..29 {
                    s.pair.next_scan = Some(Instant::now());
                    s.tick()?;
                }
                assert_eq!(
                    writes
                        .try_iter()
                        .filter(|p| p[2..4] == [0xe0, 0x51])
                        .last()
                        .unwrap()[4],
                    153
                );
                s.pair.until = Instant::now();
                s.tick()?;
                let packets: Vec<_> = writes.try_iter().collect();
                assert_eq!(packets[0][2..5], [0xe0, 0x51, 36]);
                let beacon = packets
                    .iter()
                    .find(|p| p[4..8] == 0x41c000u32.to_le_bytes())
                    .unwrap();
                assert_eq!((beacon[74], beacon[78]), (0, 36));
                assert!(s.pair.opened_at.is_none());
                s.tick()?;
                assert!(writes.try_recv().is_err());
            }
            Ok(())
        })
    }

    #[test]
    fn confirmed_startup_channel_still_scans_and_respects_manual_pairing() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut p = Pairing::new(start);
        let idle = Clients::default();
        p.reconnect_scan(start, ReconnectChannel::Confirmed);
        assert_eq!(p.tick(at(14), &idle), Tick::Idle);
        assert_eq!(p.tick(at(15), &idle), Tick::Scan);
        p.scan_complete(at(16));
        assert_eq!(p.tick(at(17), &idle), Tick::Scan);
        assert_eq!(p.tick(at(60), &idle), Tick::Close);

        p.reconnect_scan(at(61), ReconnectChannel::Confirmed);
        assert!(p.start(at(62)));
        assert!(p.accepts(at(64)));
        assert_eq!(p.tick(at(76), &idle), Tick::Idle);
        assert_eq!(p.tick(at(77), &idle), Tick::Scan);
    }

    #[test]
    fn audio_channels_retry_deadline_never_leaks_into_pairing_or_a_later_scan() {
        let now = Instant::now();
        let at = |s| now + Duration::from_secs(s);
        let mut p = Pairing::new(now);
        p.reconnect_scan(now, ReconnectChannel::AudioRetry);
        assert_eq!(p.next_scan, Some(at(5)));
        assert!(p.start(at(2)));
        assert!(p.accepts(at(3)));
        assert_eq!(p.next_scan, Some(at(17)));
        assert!(p.first_probe_until.is_none());
        p.close();
        p.reconnect_scan(at(3), ReconnectChannel::AudioRetry);
        p.close();
        assert!(p.first_probe_until.is_none());
        p.reconnect_scan(at(4), ReconnectChannel::AudioRetry);
        p.reconnect_scan(at(5), ReconnectChannel::Candidate);
        p.activity(at(6));
        assert_eq!(p.next_scan, Some(at(10)));
        p.reconnect_scan(at(7), ReconnectChannel::Confirmed);
        assert_eq!(p.next_scan, Some(at(22)));
    }

    #[test]
    fn reconnect_scan_shortens_only_empty_stops_and_keeps_the_pairing_window() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut p = Pairing::new(start);
        let idle = Clients::default();
        let active = Clients(BTreeMap::from([(1, Client::new([2; 6], Link::Encrypted))]));
        p.reconnect_scan(start, ReconnectChannel::Candidate);
        p.activity(start);
        assert!(!p.accepts(start));
        assert_eq!(p.tick(at(4), &idle), Tick::Idle);
        assert_eq!(p.tick(at(5), &idle), Tick::Scan);
        p.scan_complete(at(5));
        assert_eq!(p.tick(at(6), &idle), Tick::Scan);
        p.scan_complete(at(8));
        assert_eq!(p.tick(at(8), &idle), Tick::Idle);
        assert_eq!(p.tick(at(9), &idle), Tick::Scan);
        p.scan_complete(at(9));
        p.activity(at(9));
        assert_eq!(p.tick(at(10), &idle), Tick::Idle);
        assert_eq!(p.tick(at(11), &active), Tick::Idle);
        assert_eq!(p.tick(at(11), &idle), Tick::Scan);
        assert_eq!(p.tick(at(60), &idle), Tick::Close);
        assert!(p.start(at(61)));
        assert_eq!(p.tick(at(76), &idle), Tick::Scan);
        // A one-second AP restart must not consume half the listening time.
        p.scan_complete(at(77));
        assert_eq!(p.tick(at(78), &idle), Tick::Idle);
        assert_eq!(p.tick(at(79), &idle), Tick::Scan);
        assert!(p.accepts(at(120)));
        assert_eq!(p.tick(at(121), &idle), Tick::Close);
    }

    #[test]
    fn scan_timeout_preserves_active_and_invited_controllers() {
        let start = Instant::now();
        let end = start + Duration::from_secs(60);
        let mut p = Pairing::new(start);
        let idle = Clients::default();
        let active = Clients(BTreeMap::from([(1, Client::new([2; 6], Link::Encrypted))]));
        assert_eq!(p.tick(end, &active), Tick::Idle);
        assert_eq!(p.tick(end, &idle), Tick::Idle);
        assert!(p.start(end));
        p.verify([2; 6], end + Duration::from_secs(60));
        p.activity(end);
        assert_eq!(p.tick(end + Duration::from_secs(3), &idle), Tick::Idle);
    }

    #[test]
    fn invitation_timeout_releases_only_the_candidate_and_restores_an_idle_radio() -> io::Result<()>
    {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[4; 6]]));
            for (associated, other_player) in [(false, false), (true, false), (true, true)] {
                command(&mut s, "pair")?;
                s.pair.next_scan = Some(Instant::now());
                s.tick()?;
                s.event(&pkt(0x70, &[0x70, 1]))?;
                if associated {
                    s.event(&pkt(0, &[]))?;
                    assert!(s.clients.existing_slot([2; 6]).is_some());
                }
                if other_player {
                    s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
                }
                // Advance the invitation deadline without sleeping in the test.
                s.pair.until = s
                    .bonds
                    .invite([2; 6], Instant::now() - Duration::from_secs(60));
                writes.try_iter().for_each(drop);
                s.tick()?;
                assert_eq!(s.pair.feedback, Some(PairingFeedback::TimedOut));
                assert!(s.clients.existing_slot([2; 6]).is_none());
                assert_eq!(s.clients.0.len(), usize::from(other_player));
                let tunes: Vec<_> = writes
                    .try_iter()
                    .filter(|p| p[2..4] == [0xe0, 0x51])
                    .map(|p| p[4])
                    .collect();
                if other_player {
                    assert!(tunes.is_empty());
                } else {
                    assert_eq!(tunes, [36]);
                }
                s.tick()?;
                assert!(writes.try_recv().is_err());
            }
            Ok(())
        })
    }

    #[test]
    fn startup_scan_does_not_open_pairing() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mut request = wire::tests::incoming(255, [2; 6], 0x70, &[0x70, 1], false);
            request[40..46].copy_from_slice(&radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            writes.try_iter().for_each(drop);
            s.pair.next_scan = Some(Instant::now());
            s.tick()?;
            let beacon = writes
                .try_iter()
                .find(|p| p[4..8] == 0x41c000u32.to_le_bytes())
                .unwrap();
            assert_eq!(beacon[8 + 20 + 24 + 22], 0);
            s.event(&request)?;
            assert!(writes.try_recv().is_err());

            let button = [0, 0, 0x40, 8, 0, 0, 0, 0];
            s.event(&button)?;
            assert!(s.pair.opened_at.is_some());
            s.event(&request)?;
            assert!(s.pair.opened_at.is_none());
            assert_eq!(writes.try_iter().filter(|p| p[2..4] == [8, 5]).count(), 1);
            s.event(&request)?;
            assert!(writes.try_recv().is_err());

            s.event(&button)?;
            writes.try_iter().for_each(drop);
            // An event may arrive after expiry but before the next timer tick.
            s.pair.until = Instant::now();
            let before = s.snapshot(s.pair.until - Duration::from_nanos(1));
            assert!(before.pairing && before.pairing_seconds == 1);
            let expired = s.snapshot(s.pair.until);
            assert!(!expired.pairing && expired.pairing_seconds == 0);
            s.event(&request)?;
            assert!(writes.try_recv().is_err());
            s.tick()?;
            assert!(s.pair.opened_at.is_none());
            Ok(())
        })
    }

    pub(super) fn expired_request() -> RequestTimer {
        let start = Instant::now() - Duration::from_secs(2);
        let mut timer = RequestTimer::new(start);
        for step in 1..=3 {
            assert!(matches!(
                timer.tick(start + Duration::from_millis(500 * step)),
                Retry::Send
            ));
        }
        timer
    }

    #[test]
    fn failed_and_silent_associations_release_slots_without_disturbing_players() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let packet = |id, kind, body: &[u8]| {
                let mut bytes = wire::tests::incoming(id, [2, 0, 0, 0, 0, id], kind, body, false);
                bytes[40..46].copy_from_slice(&ap);
                bytes
            };
            let mut s = Session::new(
                radio,
                false,
                Instant::now(),
                Bonds::fixture((1..=16).map(|id| [2, 0, 0, 0, 0, id])),
            );
            let announce = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
            for id in 1..=16 {
                s.event(&packet(id, 0, &[]))?;
                s.event(&packet(id, 0x88, &announce))?;
                let ep = s
                    .clients
                    .0
                    .get_mut(&id)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                ep.auth_deadline = Some(Instant::now());
            }
            assert_eq!(s.clients.slot([4; 6], &s.reconnects), None);
            writes.try_iter().for_each(drop);
            s.tick()?;
            assert!(s.clients.0.is_empty());
            assert!(
                s.last_disconnect
                    .as_ref()
                    .unwrap()
                    .ends_with("(security exchange timed out)")
            );
            assert_eq!(
                writes
                    .try_iter()
                    .filter(|p| p[2..8] == [0x30, 0x50, 2, 0, 0, 0])
                    .count(),
                16
            );

            s.event(&packet(1, 0, &[]))?;
            s.clients.0.get_mut(&1).unwrap().link = Link::Encrypted;
            for announced in [false, true] {
                s.event(&packet(2, 0, &[]))?;
                if announced {
                    s.event(&packet(2, 0x88, &announce))?;
                }
                s.clients.0.get_mut(&2).unwrap().link = Link::Open {
                    deadline: Instant::now(),
                };
                s.event(&packet(2, 0, &[]))?; // duplicates cannot extend the deadline
                writes.try_iter().for_each(drop);
                s.tick()?;
                assert!(
                    s.last_disconnect
                        .as_ref()
                        .unwrap()
                        .ends_with("(controller authentication timed out)")
                );
                let retry = wire::frame(0xa0, ap, [2, 0, 0, 0, 0, 2], &[1, 0]);
                assert!(
                    !writes
                        .try_iter()
                        .any(|p| p.get(24..24 + retry.len()) == Some(&retry))
                );
                assert_eq!(s.clients.slot([4; 6], &s.reconnects), Some(2));
            }

            s.event(&packet(2, 0, &[]))?;
            s.event(&packet(2, 0x88, &announce))?;
            s.event(&packet(
                2,
                0x88,
                &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE),
            ))?;
            let ep = s
                .clients
                .0
                .get_mut(&2)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            *ep.start_request.as_mut().unwrap() = expired_request();
            s.tick()?;
            assert!(
                s.last_disconnect
                    .as_ref()
                    .unwrap()
                    .ends_with("(timed out awaiting active status before authentication)")
            );
            assert!(s.clients.0[&1].connected());

            s.event(&packet(2, 0, &[]))?;
            s.event(&packet(2, 0x88, &announce))?;
            s.event(&packet(
                2,
                0x88,
                &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE),
            ))?;
            s.event(&packet(2, 0x88, &gip::packet(3, SYSTEM, 3, &[0x80])))?;
            assert!(s.clients.0[&2].endpoints[&0].security.is_some());
            s.event(&packet(2, 0x88, &gip::packet(6, SYSTEM, 4, &[0xff])))?;
            assert_eq!(s.clients.0.len(), 1);
            assert!(s.clients.0[&1].link == Link::Encrypted);
            Ok(())
        })
    }

    #[test]
    fn reassociation_restarts_discovery_with_the_original_deadline() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            let first = Instant::now() - Duration::from_secs(1);
            let hello = pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]));
            let metadata = pkt(0x88, &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE));
            let active = pkt(0x88, &gip::packet(3, SYSTEM, 3, &[0x80]));
            s.handle(Some(Event::Associate([2; 6])), first)?;
            s.event(&hello)?;
            s.event(&metadata)?;
            s.event(&active)?;
            let original = s.clients.0[&1].link;
            assert!(s.clients.0[&1].endpoints[&0].security.is_some());
            writes.try_iter().for_each(drop);
            // An immediate duplicate can wait in the USB queue during authentication.
            s.handle(
                Some(Event::Associate([2; 6])),
                first + Duration::from_millis(249),
            )?;
            assert!(writes.try_recv().is_err());
            assert!(s.clients.0[&1].endpoints[&0].security.is_some());

            // The controller restarts before Finished, with the same identity.
            s.event(&pkt(0, &[]))?;
            s.event(&hello)?;
            assert!(s.clients.0[&1].link == original);
            assert!(
                writes
                    .try_iter()
                    .any(|p| p.get(60..64) == Some(&[4, SYSTEM, 1, 0]))
            );
            let ep = &s.clients.0[&1].endpoints[&0];
            assert!(ep.request.is_some() && ep.security.is_none() && ep.tx.is_none());
            s.event(&metadata)?;
            s.event(&active)?;
            assert!(s.clients.0[&1].endpoints[&0].security.is_some());
            Ok(())
        })
    }

    #[test]
    fn queued_pair_requests_belong_to_their_original_window() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([]));
            let opened = Instant::now() - Duration::from_secs(2);
            let reopened = opened + Duration::from_secs(1);
            s.start_pairing(opened)?;
            s.end_pairing(PairingFeedback::Cancelled)?;
            s.start_pairing(reopened)?;
            writes.try_iter().for_each(drop);

            // A queued request must not consume a later invitation.
            let stale = [2; 6];
            s.handle(Some(Event::Pair(stale)), reopened - Duration::from_nanos(1))?;
            assert!(s.pair.accepts(Instant::now()));
            assert!(s.pair.candidate.is_none());
            assert!(!s.bonds.admits(stale, Instant::now()));
            assert!(writes.try_recv().is_err());

            // Repeating the command keeps the same window and its queued requests.
            s.start_pairing(Instant::now())?;
            let fresh = [4; 6];
            s.handle(Some(Event::Pair(fresh)), reopened)?;
            assert_eq!(s.pair.candidate, Some(fresh));
            assert!(s.bonds.invited(fresh, Instant::now()));

            // Receipt inside the window cannot keep an expired window alive.
            s.end_pairing(PairingFeedback::Cancelled)?;
            s.handle(
                Some(Event::Button),
                Instant::now() - Duration::from_secs(61),
            )?;
            let queued = s.pair.until - Duration::from_millis(1);
            s.handle(Some(Event::Pair(stale)), queued)?;
            assert!(s.pair.candidate.is_none());
            assert!(!s.bonds.admits(stale, Instant::now()));
            Ok(())
        })
    }

    #[test]
    fn delayed_usb_events_cannot_cross_a_reconnect() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mac = [2; 6];
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([mac]));
            // The WLAN and command readers can enqueue packets out of read order.
            let old = Instant::now() - Duration::from_millis(10);
            let new = old + Duration::from_millis(5);
            s.handle(Some(Event::Associate(mac)), old)?;
            s.handle(Some(Event::Lost(1)), old)?;
            s.handle(Some(Event::Associate(mac)), new)?;
            writes.try_iter().for_each(drop);
            s.handle(Some(Event::Lost(1)), old)?;
            s.handle(Some(Event::Disassociate(1, mac)), old)?;
            assert_eq!(s.clients.existing_slot(mac), Some(1));
            let hello = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
            let announce = || Event::Gip(1, mac, false, &hello, None, None);
            s.handle(Some(announce()), old)?;
            assert!(writes.try_recv().is_err());
            // Even queued packets read before dispatch time belong to this attempt.
            s.handle(Some(announce()), new + Duration::from_millis(1))?;
            let client = s.clients.0.get_mut(&1).unwrap();
            assert!(client.endpoints[&0].request.is_some());
            client.link = Link::key_installed(3, Instant::now());
            s.handle(Some(Event::Encrypt(1, mac)), old)?;
            assert!(matches!(s.clients.0[&1].link, Link::KeyInstalled { .. }));
            s.handle(Some(Event::Encrypt(1, mac)), Instant::now())?;
            assert!(s.clients.0[&1].awaiting_discovery());
            s.handle(Some(Event::Lost(1)), Instant::now())?;
            assert!(s.clients.0.is_empty());
            Ok(())
        })
    }

    #[test]
    fn first_confirmation_timeout_requests_reassociation_without_reset() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mac = [2; 6];
            let now = Instant::now();
            let mut s = Session::new(radio, false, now, Bonds::fixture([mac]));
            let channel = s.r.channel();
            s.handle(Some(Event::Associate(mac)), now)?;
            s.clients.0.get_mut(&1).unwrap().link =
                Link::key_installed(3, now - Duration::from_secs(5));
            s.pair.next_scan = Some(now);
            writes.try_iter().for_each(drop);
            s.tick()?;
            assert!(s.clients.0.is_empty() && s.reconnects.0.is_empty());
            let retry = wire::frame(0xa0, s.r.mac, mac, &[1, 0]);
            assert_eq!(
                writes
                    .try_iter()
                    .filter(|p| p.get(24..24 + retry.len()) == Some(&retry))
                    .count(),
                1
            );
            assert!(s.bonds.paired().contains_key(&mac));
            s.tick()?;
            assert_eq!(s.r.channel(), channel);
            s.pair.next_scan = Some(Instant::now());
            s.tick()?;
            assert_ne!(s.r.channel(), channel);
            Ok(())
        })
    }

    #[test]
    fn encryption_timeout_after_loss_requests_reassociation_and_cancels_reset_on_success()
    -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let start = Instant::now();
            let station = [2; 6];
            let ap = radio.mac;
            let packet = controller_packets(ap);
            let assoc = packet(0, &[]);
            let confirm = packet(0x70, &wire::ENCRYPT_CONFIRM);
            let mut s = Session::new(radio, false, start, Bonds::fixture([station]));
            s.event(&assoc)?;
            // Stand in for the completed, verified key exchange at each association.
            s.clients.0.get_mut(&1).unwrap().link = Link::key_installed(3, start);
            s.event(&confirm)?;
            assert!(s.clients.0[&1].link == Link::Encrypted);
            s.event(&[0, 0, 0xe0, 8, 1, 0, 0, 0, 0, 0, 0, 0])?;
            assert!(s.clients.0.is_empty());
            s.event(&assoc)?;
            s.clients.0.get_mut(&1).unwrap().link =
                Link::key_installed(4, start - Duration::from_secs(5));
            s.tick()?;
            assert!(s.clients.0.is_empty());
            let retry = wire::frame(0xa0, ap, station, &[1, 0]);
            assert!(
                writes
                    .try_iter()
                    .any(|p| p.get(24..24 + retry.len()) == Some(&retry))
            );
            assert!(!s.reconnects.reset_due(&s.clients, &s.pair, start));

            s.event(&assoc)?;
            s.event(&confirm)?; // a stale confirmation cannot finish the new association
            assert!(matches!(s.clients.0[&1].link, Link::Open { .. }));
            let due = s.reconnects.0[0].reset_at.unwrap();
            assert!(!s.reconnects.reset_due(&s.clients, &s.pair, due));
            s.clients.0.get_mut(&1).unwrap().link = Link::key_installed(5, Instant::now());
            assert!(!s.reconnects.reset_due(&s.clients, &s.pair, due));
            s.event(&confirm)?;
            assert!(s.clients.0[&1].link == Link::Encrypted);
            assert!(
                !s.reconnects
                    .reset_due(&s.clients, &s.pair, start + Duration::from_secs(60))
            );
            assert!(s.reconnects.0.is_empty());
            Ok(())
        })
    }

    #[test]
    fn reset_requires_a_failed_reconnect_and_spares_other_controllers() {
        let now = Instant::now();
        let peer = [2; 6];
        let mut recovery = Reconnects::default();
        let mut clients = Clients::default();
        let mut pair = Pairing::new(now);
        let at = |seconds| now + Duration::from_secs(seconds);
        recovery.confirmation_expired(peer, now);
        assert!(!recovery.reset_due(&clients, &pair, at(60)));
        recovery.lost(peer, 1, None);
        assert!(!recovery.reset_due(&clients, &pair, at(60)));
        recovery.confirmation_expired(peer, now);
        assert!(!recovery.reset_due(&clients, &pair, at(14)));
        assert!(recovery.reset_due(&clients, &pair, at(15)));
        assert!(!recovery.reset_due(&clients, &pair, at(16)));

        recovery.lost(peer, 1, None);
        recovery.confirmation_expired(peer, now);
        recovery.confirmation_expired(peer, at(6));
        assert!(recovery.reset_due(&clients, &pair, at(6)));

        recovery.lost(peer, 1, None);
        recovery.confirmation_expired(peer, now);
        clients.0.insert(1, Client::new([4; 6], Link::Encrypted));
        assert!(!recovery.reset_due(&clients, &pair, at(15)));
        clients.0.clear();
        assert!(!recovery.reset_due(&clients, &pair, at(20)));

        pair.start(now);
        recovery.confirmation_expired(peer, now);
        assert!(!recovery.reset_due(&clients, &pair, at(15)));
        pair.verify([4; 6], at(60));
        recovery.confirmation_expired(peer, now);
        assert!(!recovery.reset_due(&clients, &pair, at(15)));
        pair.finish(PairingFeedback::Cancelled);
        assert!(!recovery.reset_due(&clients, &pair, at(20)));
    }

    #[test]
    fn usb_reset_waits_for_another_players_gamepad_reservation() {
        let now = Instant::now();
        let at = |seconds| now + Duration::from_secs(seconds);
        let mut clients = Clients::default();
        let pair = Pairing::new(now);
        let a = [2; 6];
        let b = [4; 6];
        let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let paused = || {
            Some(Box::new(PausedPad {
                identity: Identity::parse(&[0; 28]).unwrap(),
                input_nickname: None,
                pad: Pad::recording(profile),
                until: at(30),
            }))
        };
        let pending = || {
            let mut recovery = Reconnects::default();
            recovery.lost(a, 1, paused());
            recovery.confirmation_expired(a, now);
            recovery
        };
        // A's own reservation cannot block recovery.
        assert!(pending().reset_due(&clients, &pair, at(15)));
        for returns in [false, true] {
            let mut recovery = pending();
            recovery.lost(b, 2, paused());
            assert!(!recovery.reset_due(&clients, &pair, at(15)));
            if returns {
                // A live session cancels the deferred reset permanently.
                clients.0.insert(2, Client::new(b, Link::open(at(16))));
                assert!(!recovery.reset_due(&clients, &pair, at(16)));
                clients.0.clear();
            }
            assert!(!recovery.reset_due(&clients, &pair, at(29)));
            assert_eq!(recovery.reset_due(&clients, &pair, at(30)), !returns);
            assert!(!recovery.reset_due(&clients, &pair, at(31)));
        }
    }

    #[test]
    fn bulk_read_survives_transient_enomem() {
        let mut reads = [Err(io::Error::from_raw_os_error(nix::libc::ENOMEM)), Ok(17)].into_iter();
        assert_eq!(
            read_endpoint(0x84, 0x8400, || reads.next().unwrap()).unwrap(),
            17
        );
    }

    #[test]
    fn bulk_read_limits_retries_and_preserves_errno() {
        for (errno, expected_attempts) in [
            (nix::libc::ENOMEM, 5),
            (nix::libc::ENODEV, 1),
            (nix::libc::ETIMEDOUT, 1),
            (nix::libc::EINTR, 1),
            (nix::libc::EPIPE, 1),
        ] {
            let mut attempts = 0;
            let result: io::Result<usize> = read_endpoint(0x85, 0x0654, || {
                attempts += 1;
                assert!(attempts <= expected_attempts);
                Err(io::Error::from_raw_os_error(errno))
            });
            assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
            assert_eq!(attempts, expected_attempts);
        }
    }

    #[test]
    fn lost_security_completion_reuses_its_sequence_until_confirmation_or_expiry() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut open = Link::open(start);
        assert!(!open.accepts_confirmation(start));
        assert!(matches!(
            open.poll_confirmation(at(1000)),
            Confirmation::Wait
        ));

        let mut pending = Link::key_installed(10, start);
        assert!(matches!(
            pending.poll_confirmation(at(999)),
            Confirmation::Wait
        ));
        // These six bytes are the host completion in both Windows recordings.
        let recorded = [6, SYSTEM, 10, 2, 1, 0];
        for ms in [1000, 2000, 3000] {
            let Confirmation::Repeat(sequence) = pending.poll_confirmation(at(ms)) else {
                panic!("missing retry")
            };
            assert_eq!(security_complete(0, sequence), recorded);
            assert!(matches!(
                pending.poll_confirmation(at(ms)),
                Confirmation::Wait
            ));
        }
        assert!(pending.accepts_confirmation(at(3999)));
        assert!(!pending.accepts_confirmation(at(4000)));
        assert!(matches!(
            pending.poll_confirmation(at(4000)),
            Confirmation::Expired
        ));

        let mut encrypted = Link::Encrypted;
        assert!(encrypted.accepts_confirmation(at(5000)));
        assert!(matches!(
            encrypted.poll_confirmation(at(5000)),
            Confirmation::Wait
        ));
    }

    pub(super) fn hello(index: u8, vendor: u16, product: u16, firmware: [u16; 4]) -> Vec<u8> {
        let mut payload = [0; 28];
        payload[..6].copy_from_slice(&[99, 1, 2, 3, 0xfb, 0xff]);
        payload[8..10].copy_from_slice(&vendor.to_le_bytes());
        payload[10..12].copy_from_slice(&product.to_le_bytes());
        for (field, value) in payload[12..20]
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(firmware)
        {
            field.copy_from_slice(&value.to_le_bytes());
        }
        payload[22..28].copy_from_slice(&[1, 0, 1, 0, 1, 0]);
        gip::packet(2, SYSTEM | index, 1, &payload)
    }

    #[test]
    fn unsupported_expansion_and_vendor_commands_leave_primary_discovery_running() -> io::Result<()>
    {
        let writes = std::cell::RefCell::new(Vec::new());
        let tx = |data: &[u8], _| {
            writes.borrow_mut().push(data.to_vec());
            Ok(())
        };
        let mut test = TriggerTest::new(false);
        let mut peer = Client::new([2; 6], Link::Encrypted);
        let primary = hello(0, 0x1234, 0xbabe, [1, 0, 2, 3]);
        let accessory = hello(3, 0x2345, 0x42, [1, 0, 0, 0]);
        peer.receive(
            1,
            &[primary.clone(), accessory.clone(), accessory].concat(),
            &tx,
            &mut test,
        )?;
        assert_eq!(*writes.borrow(), [[4, 0x20, 1, 0], [4, 0x23, 1, 0]]);
        let mut unknown = metadata::SAMPLE;
        unknown[16 + 0x29 + 3] = b'?';
        let mut blob = vec![4, 0x23, 8, 0xb6, 1];
        blob.extend(unknown);
        // Vendor messages may use the same opcode as system power status.
        blob.extend([3, 0, 1, 4, 0, 0, 0, 0]);
        peer.receive(1, &blob, &tx, &mut test)?;
        assert!(peer.endpoints[&0].request.is_some());
        assert!(peer.endpoints[&3].request.is_none() && peer.endpoints[&3].pad.is_none());
        assert_eq!(
            &writes.borrow()[2..],
            &[gip::packet(5, SYSTEM | 3, 2, &[0])]
        );
        peer.receive(1, &[3, 0x20, 2, 4, 0, 0, 0, 0], &tx, &mut test)?;
        assert_eq!(peer.endpoints.len(), 1);
        peer.receive(1, &primary, &tx, &mut test)?;
        assert_eq!(writes.borrow().last().unwrap(), &[4, 0x20, 1, 0]);
        Ok(())
    }

    #[test]
    #[ignore = "requires writable /dev/uhid, HID battery support and running UPower"]
    fn linux_upower_battery_lifecycle() {
        use std::process::Command;
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        // Replay an encrypted radio peer. Keep serving UHID reads while
        // upowerd discovers both logical devices and observes their changes.
        let worker = thread::spawn(move || -> io::Result<()> {
            let mut peer = Client::new([2; 6], Link::Encrypted);
            let bonds = Bonds::fixture([peer.mac]);
            let mut test = TriggerTest::new(false);
            let transmit = |_: &[u8], _| Ok(());
            loop {
                match rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(packet) => peer.receive(1, &packet, &transmit, &mut test)?,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                peer.tick(1, &transmit, &mut test, &bonds)?;
            }
        });
        for (index, name, messages) in [
            (
                1,
                "Microsoft.Xbox.Input.Wheel",
                &[(32, 17, 16), (33, 11, 16), (10, 3, 8)][..],
            ),
            (2, "Example.UnknownAccessory", &[][..]),
        ] {
            let mut announce = hello(index, 0xfade, 0xbeef, [1, 0, 0, 0]);
            announce[4..12].copy_from_slice(&u64::from(std::process::id()).to_le_bytes());
            tx.send(announce).unwrap();
            tx.send(gip::packet(
                4,
                SYSTEM | index,
                2,
                &metadata::class_example(name, &[], &[], messages),
            ))
            .unwrap();
        }
        let wheel = "Racing wheel (fade:beef)";
        let expansion = "GIP device (fade:beef)";
        let wait = |expected: &[(&str, Option<(&str, &str)>)]| {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let out = Command::new("upower")
                    .env("LC_ALL", "C")
                    .arg("-d")
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let dump = String::from_utf8(out.stdout).unwrap();
                if expected.iter().all(|(name, values)| {
                    let dev = dump.split("Device: ").find(|dev| dev.contains(name));
                    match (dev, values) {
                        (None, None) => true,
                        (Some(dev), Some((percent, state))) => [
                            ("percentage:", *percent),
                            ("state:", *state),
                            ("power supply:", "no"),
                        ]
                        .iter()
                        .all(|(key, val)| {
                            dev.lines().any(|line| {
                                line.trim()
                                    .strip_prefix(key)
                                    .is_some_and(|v| v.trim() == *val)
                            })
                        }),
                        _ => false,
                    }
                }) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "UPower did not reach {expected:?}"
                );
                thread::sleep(Duration::from_millis(50));
            }
        };
        tx.send(gip::packet(3, SYSTEM | 1, 3, &[0x86])).unwrap();
        tx.send(gip::packet(3, SYSTEM | 2, 3, &[0x99, 0, 0, 0]))
            .unwrap();
        wait(&[
            (wheel, Some(("50%", "discharging"))),
            (expansion, Some(("25%", "charging"))),
        ]);
        tx.send(gip::packet(3, SYSTEM | 2, 4, &[0x89])).unwrap();
        wait(&[(expansion, Some(("25%", "discharging")))]);
        tx.send(gip::packet(3, SYSTEM | 1, 5, &[0x80])).unwrap();
        wait(&[(wheel, None), (expansion, Some(("25%", "discharging")))]);
        tx.send(gip::packet(3, SYSTEM | 1, 6, &[0x84])).unwrap();
        wait(&[(wheel, Some(("5%", "discharging")))]);
        tx.send(gip::packet(3, SYSTEM | 1, 7, &[0x87])).unwrap();
        wait(&[(wheel, Some(("85%", "discharging")))]);
        tx.send(gip::packet(3, SYSTEM | 2, 7, &[0x08])).unwrap();
        wait(&[(wheel, Some(("85%", "discharging"))), (expansion, None)]);
        drop(tx);
        worker.join().unwrap().unwrap();
        wait(&[(wheel, None), (expansion, None)]);
    }

    #[test]
    fn protected_input_rejects_replay_and_management_cannot_evict_peer() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            assert!(s.pair.opened_at.is_none());
            s.event(&pkt(0, &[]))?;
            assert_eq!(s.clients.0.len(), 1);
            s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
            s.event(&pkt(0x88, &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE)))?;
            let client = s.clients.0.get_mut(&1).unwrap();
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            // Model the post-Finished state only.
            client.link = Link::key_installed(3, Instant::now());
            s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
            let view = s.snapshot(Instant::now());
            assert!(view.devices[0].encrypted);
            assert_eq!(view.devices[0].state, crate::status::State::Identifying);
            assert_eq!(view.connected, 0);
            let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
            s.event(&pkt(0x88, &identify))?;
            assert!(s.clients.0[&1].awaiting_discovery());
            s.event(&pkt(0x4188, &identify))?;
            let view = s.snapshot(Instant::now());
            assert_eq!(view.connected, 0);
            assert_eq!(view.devices[0].state, crate::status::State::Starting);
            s.event(&pkt(0x4188, &gip::packet(0x20, 0, 1, &[0; 14])))?;
            assert_eq!(s.snapshot(Instant::now()).connected, 1);
            let press = pkt(0x4188, &gip::packet(7, SYSTEM, 4, &[1, 0x5b]));
            let release = pkt(0x4188, &gip::packet(7, SYSTEM, 5, &[0, 0x5b]));
            for p in [&press, &release, &press] {
                s.event(p)?;
            }
            let events = s
                .clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap()
                .pad
                .as_mut()
                .unwrap()
                .take_events();
            let values = events
                .iter()
                .filter(|e| e.code() == evdev::KeyCode::BTN_MODE.0)
                .map(|e| e.value())
                .collect::<Vec<_>>();
            assert_eq!(values, [1, 0]);
            s.event(&pkt(0, &[]))?;
            s.event(&pkt(0xa0, &[]))?;
            assert!(s.clients.0[&1].link == Link::Encrypted);
            assert!(s.clients.0[&1].endpoints[&0].pad.is_some());
            Ok(())
        })
    }
    #[test]
    fn fresh_ccmp_numbers_allow_reused_gip_sequences() -> io::Result<()> {
        let mut peer = Client::new([2; 6], Link::Encrypted);
        let mut test = TriggerTest::new(false);
        let tx = |_: &[u8], _| Ok(());
        peer.receive(1, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]), &tx, &mut test)?;
        peer.endpoints.get_mut(&0).unwrap().record_input = true;
        peer.receive(
            1,
            &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE),
            &tx,
            &mut test,
        )?;
        // A GIP sequence can wrap even when the CCMP counter is still increasing.
        for (value, sequence, down) in [(1, 4, 1), (2, 5, 0), (3, 4, 1)] {
            assert!(peer.fresh(Some(wire::PacketNumber { tid: 0, value })));
            peer.receive(
                1,
                &gip::packet(7, SYSTEM, sequence, &[down, 0x5b]),
                &tx,
                &mut test,
            )?;
        }
        let ep = peer.endpoints.get_mut(&0).unwrap();
        let events = ep.pad.as_mut().unwrap().take_events();
        let guide: Vec<_> = events
            .iter()
            .filter(|e| e.code() == evdev::KeyCode::BTN_MODE.0)
            .map(|e| e.value())
            .collect();
        assert_eq!(guide, [1, 0, 1]);
        assert!(ep.recent.is_empty());
        Ok(())
    }

    #[test]
    fn primary_cannot_claim_chatpad() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            s.event(&pkt(0, &[]))?;
            s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
            let hid = [9, 0x21, 0x11, 1, 0, 1, 0x22, 1, 0, 0xff];
            let blob = metadata::class_example("Windows.Xbox.Input.Chatpad", &hid, &[], &[]);
            s.event(&pkt(0x88, &gip::packet(4, SYSTEM, 2, &blob)))?;
            assert!(s.clients.0.is_empty());
            Ok(())
        })
    }

    #[test]
    fn reconnect_pauses_input_and_retries_identification_under_encryption() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            s.event(&pkt(0, &[]))?;
            s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 1, 279, 2])))?;
            let c = s.clients.0.get_mut(&1).unwrap();
            c.link = Link::key_installed(3, Instant::now());
            c.endpoints.get_mut(&0).unwrap().record_input = true;
            writes.try_iter().for_each(drop);
            s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
            let sent: Vec<_> = writes
                .try_iter()
                .filter(|p| p.get(32..34) == Some(&[0x88, 0x42]))
                .collect();
            assert_eq!(&sent[0][60..65], &[5, SYSTEM, 2, 1, 1]);
            assert_eq!(&sent[1][60..64], &[4, SYSTEM, 3, 0]);
            s.event(&pkt(0x4188, &gip::packet(0x20, 0, 1, &[0; 14])))?;
            let ep = s
                .clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            assert!(ep.pad.is_none());
            let out = std::cell::RefCell::new(Vec::new());
            let route = Route {
                id: 1,
                index: 0,
                transmit: &|data, _| {
                    out.borrow_mut().push(data.to_vec());
                    Ok(())
                },
            };
            ep.tick(
                &route,
                &mut s.trigger_test,
                Instant::now() + Duration::from_millis(510),
                true,
            )?;
            assert_eq!(
                *out.borrow(),
                [
                    gip::packet(5, SYSTEM, 4, &[1]),
                    gip::packet(5, SYSTEM, 5, &[0]),
                    gip::packet(4, SYSTEM, 6, &[])
                ]
            );
            let mut metadata = metadata::SAMPLE;
            metadata[16 + 0x16 + 3] = 1;
            s.event(&pkt(0x4188, &gip::packet(4, SYSTEM, 2, &metadata)))?;
            let ep = s
                .clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            assert!(ep.pad.is_some());
            out.borrow_mut().clear();
            let now = Instant::now();
            ep.tick(
                &route,
                &mut s.trigger_test,
                now + Duration::from_millis(500),
                true,
            )?;
            assert_eq!(*out.borrow(), [gip::packet(5, SYSTEM, 8, &[0])]);
            s.event(&pkt(0x4188, &gip::packet(0x20, 0, 3, &[0; 14])))?;
            let client = s.clients.0.get_mut(&1).unwrap();
            let ep = client.endpoints.get_mut(&0).unwrap();
            ep.tick(
                &route,
                &mut s.trigger_test,
                now + Duration::from_secs(60),
                true,
            )?;
            assert!(client.connected() && client.retirement().is_none());
            assert_eq!(out.borrow().len(), 1);
            Ok(())
        })
    }

    #[test]
    fn first_input_retries_are_bounded_and_isolated() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(
                radio,
                false,
                Instant::now(),
                Bonds::fixture([[2; 6], [4; 6]]),
            );
            s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
            let announce = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
            pair_until_metadata(&mut s, &announce)?;
            let bond = s.bonds.credential([2; 6]).unwrap();
            assert!(s.bonds.authorize([2; 6], bond, Instant::now())?);
            let client = s.clients.0.get_mut(&1).unwrap();
            client.link = Link::key_installed(3, Instant::now());
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
            writes.try_iter().for_each(drop);
            s.event(&pkt(0x4188, &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE)))?;
            // None of these can acknowledge START, restart authentication,
            // extend the deadline, or cause an extra START.
            for frame in [
                announce,
                gip::packet(3, SYSTEM, 3, &[0x80, 0]),
                gip::packet(7, SYSTEM, 4, &[1, 0x5b]),
                gip::packet(0x20, 0, 5, &[0; 13]),
            ] {
                s.event(&pkt(0x4188, &frame))?;
            }
            assert_eq!(
                writes
                    .try_iter()
                    .filter(|p| p.get(60..62) == Some(&[5, SYSTEM]))
                    .count(),
                1
            );
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Verifying));
            let client = s.clients.0.get_mut(&1).unwrap();
            assert!(!client.connected());
            let ep = client.endpoints.get_mut(&0).unwrap();
            assert!(ep.security.is_none() && ep.start_request.is_some());
            let retries = std::cell::RefCell::new(Vec::new());
            let route = Route {
                id: 1,
                index: 0,
                transmit: &|data, _| {
                    retries.borrow_mut().push(data.to_vec());
                    Ok(())
                },
            };
            let sequence = ep.system_sequence;
            let start = Instant::now() - Duration::from_secs(2);
            ep.start_request = Some(RequestTimer::new(start));
            for ms in [499, 500, 999, 1000, 1500, 1999] {
                ep.tick(
                    &route,
                    &mut s.trigger_test,
                    start + Duration::from_millis(ms),
                    true,
                )?;
                assert_eq!(retries.borrow().len(), (ms / 500) as usize);
            }
            for (step, retry) in (1..).zip(retries.into_inner()) {
                assert_eq!(retry, gip::packet(5, SYSTEM, sequence + step, &[0]));
            }
            s.tick()?;
            let view = s.snapshot(Instant::now());
            assert_eq!(view.pairing_feedback, Some(PairingFeedback::Failed));
            assert_eq!(
                view.offline[0].history.recent_disconnects[0].reason,
                "timed out waiting for first gamepad input"
            );
            let leave = wire::frame(0xa0, s.r.mac, [2; 6], &[1, 0]);
            assert!(
                writes
                    .try_iter()
                    .any(|p| p.get(24..24 + leave.len()) == Some(&leave))
            );
            assert!(s.bonds.credential([2; 6]).is_some());
            assert!(s.reconnects.0.is_empty());
            assert!(!s.clients.0.contains_key(&1) && s.clients.0[&2].connected());
            Ok(())
        })
    }

    #[test]
    fn protected_start_preserves_early_guide_overflow_and_split_paddle_order() -> io::Result<()> {
        use evdev::{KeyCode, KeyEvent};

        let profile = metadata::Profile {
            paddles: Some(metadata::Paddles::Separate),
            overflow_share: true,
            overflow_max: 24,
            ..metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
        };
        let mut overflow = [0; 21];
        overflow[3] = 1;
        let mut split = [0; 17];
        split[14] = 1;
        let guide = gip::packet(7, SYSTEM | gip::ACME, 2, &[1, 0x5b]);
        let status = gip::packet(3, SYSTEM, 5, &[0x80, 0, 0, 0]);
        let main = gip::packet(0x20, 0, 1, &[0; 14]);

        for status_first in [false, true] {
            let mut peer = Client::new([2; 6], Link::Encrypted);
            peer.endpoints.insert(
                0,
                Endpoint {
                    identity: Identity::parse(&[0; 28]),
                    protected: true,
                    gamepad_layout: true,
                    pending_gamepad: Some(profile),
                    request: Some(RequestTimer::new(Instant::now())),
                    record_input: true,
                    ..Default::default()
                },
            );
            let mut test = TriggerTest::new(false);
            let tx = std::cell::RefCell::new(Vec::new());
            let send = |packet: &[u8], _| {
                tx.borrow_mut().push(packet.to_vec());
                Ok(())
            };
            // The same button packet is ineligible before the capabilities reply.
            peer.receive(1, &guide, &send, &mut test)?;
            assert!(tx.borrow().is_empty());
            peer.receive(1, &capabilities_reply(), &send, &mut test)?;
            tx.borrow_mut().clear();
            for packet in [
                gip::packet(7, SYSTEM | 1, 1, &[1, 0x5b]),
                gip::packet(7, SYSTEM, 1, &[1, 0x5b, 0]),
                gip::packet(0x0c, 0, 1, &[0; 16]),
                gip::packet(0x26, 0, 1, &[0; 17]),
                gip::packet(0x26, 0, 2, &[0; 25]),
                guide.clone(),
                gip::packet(0x26, 0, 3, &overflow),
                guide.clone(), // Retry without a packet number. ACK again, deliver once.
                gip::packet(0x0c, 0, 4, &split),
                gip::packet(0x20, 0, 1, &[0; 13]),
            ] {
                peer.receive(1, &packet, &send, &mut test)?;
            }
            assert_eq!(peer.endpoints.len(), 1);
            assert!(peer.endpoints[&0].starting_gamepad());
            assert!(peer.endpoints[&0].pad.is_none());
            assert_eq!(peer.rx_stats.report_count(), 0);
            assert_eq!(tx.borrow().len(), 2);

            // The release shares a packet with START confirmation. A later
            // overflow release must follow all previously received changes.
            let mut packet = gip::packet(7, SYSTEM, 3, &[0, 0x5b]);
            packet.extend(if status_first { &status } else { &main });
            packet.extend(gip::packet(0x26, 0, 6, &[0; 18]));
            peer.receive(1, &packet, &send, &mut test)?;
            assert!(peer.gamepad_ready());
            assert_eq!(peer.input_ready(), !status_first);
            assert_eq!(peer.rx_stats.report_count(), u64::from(!status_first));
            let ep = peer.endpoints.get_mut(&0).unwrap();
            assert_eq!(ep.paddle_input, Some(PaddleInput::Observed));
            let mut expected = vec![
                *KeyEvent::new(KeyCode::BTN_MODE, 1),
                *KeyEvent::new(KeyCode::KEY_RECORD, 1),
            ];
            expected.extend(crate::gamepad::report(profile, 0x0c, &split).unwrap());
            expected.push(*KeyEvent::new(KeyCode::BTN_MODE, 0));
            if !status_first {
                expected.extend(crate::gamepad::report(profile, 0x20, &[0; 14]).unwrap());
            }
            expected.push(*KeyEvent::new(KeyCode::KEY_RECORD, 0));
            assert_eq!(ep.pad.as_mut().unwrap().take_events(), expected);
            peer.receive(1, &status, &send, &mut test)?;
            let ep = peer.endpoints.get_mut(&0).unwrap();
            assert!(ep.pad.as_mut().unwrap().take_events().is_empty());
            assert_eq!(tx.borrow().iter().filter(|p| p[0] == 1).count(), 2);
        }
        Ok(())
    }

    #[test]
    fn startup_flood_preserves_the_last_state_of_every_control() -> io::Result<()> {
        use evdev::{KeyCode, KeyEvent};
        let profile = metadata::Profile {
            paddles: Some(metadata::Paddles::Separate),
            overflow_share: true,
            overflow_max: 18,
            ..metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
        };
        let mut client = Client::new([2; 6], Link::Encrypted);
        let ep = client.endpoints.entry(0).or_default();
        ep.identity = Identity::parse(&[0; 28]);
        ep.pending_gamepad = Some(profile);
        ep.start_request = Some(RequestTimer::new(Instant::now()));
        ep.protected = true;
        ep.record_input = true;
        let mut test = TriggerTest::new(false);
        let send = |_: &[u8], _| Ok(());
        client.receive(1, &gip::packet(7, SYSTEM, 1, &[1, 0x5b]), &send, &mut test)?;
        let mut split = [0; 17];
        split[14] = 1;
        client.receive(1, &gip::packet(0x0c, 0, 1, &split), &send, &mut test)?;
        for seq in 1..=65 {
            let mut share = [0; 18];
            share[0] = seq % 2;
            client.receive(1, &gip::packet(0x26, 0, seq, &share), &send, &mut test)?;
        }
        assert_eq!(client.endpoints[&0].startup_inputs.len(), 32);
        client.receive(1, &gip::packet(3, SYSTEM, 2, &[0x80]), &send, &mut test)?;
        let ep = client.endpoints.get_mut(&0).unwrap();
        let events = ep.pad.as_mut().unwrap().take_events();
        assert_eq!(events[0], *KeyEvent::new(KeyCode::BTN_MODE, 1));
        let paddles = crate::gamepad::report(profile, 0x0c, &split).unwrap();
        assert!(events[1..].starts_with(&paddles));
        assert_eq!(events.last(), Some(&*KeyEvent::new(KeyCode::KEY_RECORD, 1)));
        assert!(ep.startup_inputs.is_empty());
        for bytes in [&[2, 0x5b][..], &[1, 0x5b, 0], &[0, 0x5c]] {
            client.receive(1, &gip::packet(7, SYSTEM, 3, bytes), &send, &mut test)?;
        }
        assert!(
            client
                .endpoints
                .get_mut(&0)
                .unwrap()
                .pad
                .as_mut()
                .unwrap()
                .take_events()
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn split_and_overflow_reports_cannot_be_fragmented_or_oversized() -> io::Result<()> {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let ep = client.endpoints.entry(0).or_default();
        ep.pad = Some(Pad::recording(metadata::Profile {
            paddles: Some(metadata::Paddles::Separate),
            overflow_share: true,
            overflow_max: 64,
            ..metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
        }));
        let mut test = TriggerTest::new(false);
        let send = |_: &[u8], _| panic!("rejected input must not start a transfer");
        for (cmd, size) in [(0x26, 18), (0x0c, 17)] {
            let mut packet = vec![cmd, 0xc0, 1, size, size];
            packet.extend(vec![0; usize::from(size)]);
            packet.extend([cmd, 0x80, 1, 0, size]);
            client.receive(1, &packet, &send, &mut test)?;
        }
        client.receive(1, &gip::packet(0x26, 0, 4, &[0; 61]), &send, &mut test)?;
        let ep = client.endpoints.get_mut(&0).unwrap();
        assert!(ep.pad.as_mut().unwrap().take_events().is_empty());
        let mut valid = [0; 60];
        valid[42] = 1;
        client.receive(1, &gip::packet(0x26, 0, 5, &valid), &send, &mut test)?;
        let ep = client.endpoints.get_mut(&0).unwrap();
        assert_eq!(
            ep.pad.as_mut().unwrap().take_events(),
            [*evdev::KeyEvent::new(evdev::KeyCode::KEY_RECORD, 1)]
        );
        Ok(())
    }

    #[test]
    fn protected_metadata_can_finish_across_the_last_request_deadline() -> io::Result<()> {
        let mut peer = Client::new([2; 6], Link::Encrypted);
        let mut test = TriggerTest::new(false);
        let tx = |_: &[u8], _| Ok(());
        peer.receive(1, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]), &tx, &mut test)?;
        peer.endpoints.get_mut(&0).unwrap().record_input = true;
        peer.receive(1, &metadata_fragments(0), &tx, &mut test)?;
        // All bytes arrived, but the controller still owes the GIP terminator.
        peer.endpoints.get_mut(&0).unwrap().request = Some(expired_request());
        peer.tick(1, &tx, &mut test, &Bonds::fixture([peer.mac]))?;
        assert!(peer.awaiting_discovery());
        peer.receive(1, &[4, 0xa0, 23, 0, 0xb6, 1], &tx, &mut test)?;
        peer.receive(1, &gip::packet(0x20, 0, 1, &[0; 14]), &tx, &mut test)?;
        assert!(peer.connected() && peer.endpoints[&0].input_seen);
        Ok(())
    }

    #[test]
    fn plaintext_fragments_do_not_survive_key_installation() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            s.event(&pkt(0, &[]))?;
            s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
            let fragment = pkt(0x88, &[3, SYSTEM | 0xc0, 8, 1, 1, 0]);
            s.event(&fragment)?;
            let client = s.clients.0.get_mut(&1).unwrap();
            client.link = Link::key_installed(3, Instant::now());
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            s.event(&fragment)?;
            s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
            s.event(&pkt(0x4188, &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE)))?;
            s.event(&pkt(0x4188, &[3, SYSTEM | 0x80, 8, 0, 1]))?;
            assert!(s.clients.0[&1].link == Link::Encrypted);
            assert!(s.clients.0[&1].endpoints[&0].pad.is_some());
            Ok(())
        })
    }

    // Product, firmware, report length and descriptor for both radio transports.
    pub(super) type GamepadCase = (u16, u16, u16, u16, Vec<u8>);

    pub(super) fn capabilities_reply() -> Vec<u8> {
        let mut data = [0; 34];
        data[2] = 0x17;
        gip::packet(0x1e, 0x30, 1, &data)
    }

    pub(super) fn v2_gamepads() -> [GamepadCase; 10] {
        [
            (
                0x02ea,
                3,
                1,
                14,
                metadata::gamepad_example((3, 1), 14, false),
            ),
            (
                0x0b00,
                4,
                8,
                50,
                metadata::gamepad_example((4, 8), 50, true),
            ),
            (0x0b00, 5, 10, 46, elite_metadata(10, 46)),
            (0x0b00, 5, 11, 46, elite_metadata(11, 46)),
            (0x0b00, 5, 23, 47, elite_metadata(23, 47)),
            (0x0b12, 5, 9, 44, metadata::series_example((5, 9), true)),
            (0x0b12, 5, 13, 44, metadata::series_example((5, 13), true)),
            (0x0b12, 5, 23, 44, metadata::series_example((5, 23), true)),
            (0x0b12, 5, 23, 32, metadata::series_example((5, 23), false)),
            // A synthetic, unlisted product must follow the same contract.
            (
                0x7ffe,
                3,
                1,
                14,
                metadata::gamepad_example((3, 1), 14, false),
            ),
        ]
    }

    #[test]
    fn v2_enrollment_and_idle_reconnect_use_fresh_keys_and_protected_input() -> io::Result<()> {
        check_v2_sessions(&v2_gamepads())
    }

    #[test]
    #[ignore = "requires local One S and Elite Series 2 metadata excerpts"]
    fn recorded_v2_metadata_enrollment_and_idle_reconnect() -> io::Result<()> {
        check_v2_sessions(&recorded_v2_gamepads()?)
    }

    pub(super) fn recorded_v2_gamepads() -> io::Result<[GamepadCase; 2]> {
        let one = std::fs::read(".xax-local/fixtures/gip-v2/one-s-3.1.bin")?;
        let elite = std::fs::read(".xax-local/fixtures/gip-v2/elite-2-4.8.bin")?;
        assert_eq!(
            crate::trust::fingerprint(&one),
            "216f6ea5bd891c9b1f50ea740143420bad0b39aebb0d3bb00fa86c5fe6288e0c"
        );
        assert_eq!(
            crate::trust::fingerprint(&elite),
            "8b342e0d1703902fcbb9f6b401656859fe817d519c9351de258446bc32c3f3e6"
        );
        Ok([(0x02ea, 3, 1, 14, one), (0x0b00, 4, 8, 50, elite)])
    }

    fn check_v2_sessions(cases: &[GamepadCase]) -> io::Result<()> {
        use crate::security::synthetic::{prepare_v2, protected_frame};
        use openssl::{
            ec::{EcGroup, EcKey},
            nid::Nid,
        };

        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let root = std::env::temp_dir().join(format!("xax-v2-{}", crate::hex(&salt)));
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let pkt = controller_packets(ap);
            for &(pid, major, minor, len, ref metadata) in cases {
                let dir = root.join(format!("{pid}-{major}-{minor}-{len}"));
                let identity = EcKey::generate(&group)?;
                let identify = gip::packet(4, SYSTEM, 2, metadata);
                let mut previous = None;
                for reconnect in [false, true] {
                    let mut s = Session::new(radio, false, Instant::now(), Bonds::load(&dir, ap)?);
                    if reconnect {
                        s.pair.next_scan = Some(Instant::now());
                        s.tick()?;
                        s.pair.until = Instant::now();
                        s.tick()?;
                    } else {
                        s.event(&pkt(0, &[]))?;
                        assert!(s.clients.0.is_empty());
                        s.event(&[0, 0, 0x40, 8, 0, 0, 0, 0])?;
                        s.event(&pkt(0x70, &[0x70, 1]))?;
                    }
                    assert!(s.pair.opened_at.is_none());
                    s.event(&pkt(0, &[]))?;
                    s.event(&pkt(0x88, &hello(0, 0x045e, pid, [major, minor, 0, 0])))?;
                    s.event(&pkt(0x88, &identify))?;
                    s.event(&pkt(0x88, &gip::packet(3, SYSTEM, 3, &[0x80])))?;
                    let ep = s
                        .clients
                        .0
                        .get_mut(&1)
                        .unwrap()
                        .endpoints
                        .get_mut(&0)
                        .unwrap();
                    ep.record_input = true;
                    let (auth, finish, device) =
                        prepare_v2(ep.security.take().unwrap(), &identity)?;
                    ep.security = Some(auth);
                    writes.try_iter().for_each(drop);
                    s.event(&pkt(0x88, &gip::packet(6, SYSTEM, 10, &finish)))?;
                    let tx: Vec<_> = writes.try_iter().collect();
                    let register = |address: u32| {
                        tx.iter()
                            .find(|p| p[4..8] == address.to_le_bytes())
                            .unwrap()
                    };
                    let host = LinkKey::new(register(0x418020)[8..24].try_into().unwrap());
                    assert!(*host == *device);
                    assert_eq!(&register(0x41a008)[8..16], &[1, 0, 0, 0x20, 0, 0, 0, 0]);
                    if let Some(old) = previous {
                        assert!(old != host);
                        assert!(protected_frame(&old, &device, ap, 1, &identify).is_err());
                    }
                    assert!(command(&mut s, "unpair 1")?.starts_with("ERR "));
                    s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
                    let commands: Vec<_> = writes
                        .try_iter()
                        .filter(|p| p.get(32..34) == Some(&[0x88, 0x42]))
                        .collect();
                    assert_eq!(commands.len(), 1);
                    assert!(matches!(&commands[0][60..], [0x1e, 0x30, _, 1, 0, ..]));
                    s.event(&pkt(0x88, &identify))?;
                    assert!(command(&mut s, "paired")?.contains("pending"));
                    assert_eq!(
                        s.pair.feedback,
                        (!reconnect).then_some(PairingFeedback::Verifying)
                    );
                    assert!(command(&mut s, "unpair 1")?.starts_with("ERR "));
                    assert_eq!(s.snapshot(Instant::now()).connected, 0);
                    s.event(&protected_frame(
                        &host,
                        &device,
                        ap,
                        1,
                        &capabilities_reply(),
                    )?)?;
                    assert!(s.clients.0[&1].endpoints[&0].pad.is_none());
                    assert_eq!(s.snapshot(Instant::now()).connected, 0);
                    assert!(command(&mut s, "paired")?.contains("pending"));
                    assert_eq!(
                        s.pair.feedback,
                        (!reconnect).then_some(PairingFeedback::Verifying)
                    );
                    let active = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
                    s.event(&protected_frame(&host, &device, ap, 2, &active)?)?;
                    assert!(s.clients.0[&1].gamepad_ready());
                    assert!(!s.clients.0[&1].input_ready());
                    assert!(command(&mut s, "paired")?.contains("slot 1"));
                    let ready = s.snapshot(Instant::now());
                    assert_eq!(ready.connected, 1);
                    assert_eq!(ready.devices[0].wireless.as_ref().unwrap().input_reports, 0);
                    assert_eq!(ready.pairing_feedback.is_some(), !reconnect);
                    let mut report = vec![0; usize::from(len)];
                    report[0] = 0x10;
                    let input = gip::packet(0x20, 0, 4, &report);
                    s.event(&protected_frame(&host, &device, ap, 3, &input)?)?;
                    let view = s.snapshot(Instant::now());
                    assert_eq!(view.connected, 1);
                    assert_eq!(view.devices[0].authentication, Some(2));
                    let expected = (!reconnect).then(|| PairingFeedback::Paired {
                        slot: 1,
                        name: view.devices[0].endpoint.name.clone(),
                    });
                    assert_eq!(view.pairing_feedback, expected);
                    assert!(s.clients.0[&1].endpoints[&0].input_seen);
                    if reconnect {
                        writes.try_iter().for_each(drop);
                        assert_eq!(command(&mut s, "unpair 1")?, "OK Unpaired 020202020202");
                        assert!(s.snapshot(Instant::now()).offline.is_empty());
                        let packets: Vec<_> = writes.try_iter().collect();
                        let mut commands = packets
                            .iter()
                            .filter(|p| matches!(p.get(60..65), Some([5, SYSTEM, _, 1, 4])));
                        let off = commands.next().expect("power-off on unpair");
                        assert_eq!(&off[32..34], &0x4288u16.to_le_bytes());
                        assert_eq!(&off[36..42], &[2; 6]);
                        assert!(commands.next().is_none());
                        assert!(
                            packets.iter().any(
                                |p| p[4..8] == 0x418020u32.to_le_bytes() && p[8..24] == [0; 16]
                            )
                        );
                        s.event(&pkt(0, &[]))?;
                        assert!(s.clients.0.is_empty());
                        assert!(Bonds::load(&dir, ap)?.paired().is_empty());
                    }
                    previous = Some(host);
                }
            }
            Ok(())
        })?;
        std::fs::remove_dir_all(root)
    }

    #[test]
    fn original_controller_reconnect_advances_transmit_pn_after_driver_restart() -> io::Result<()> {
        let bond = Bond {
            issuer: crate::trust::Issuer::Microsoft,
            vendor: 0x045e,
            product: 0x02d1,
            version: 1,
            fingerprint: [1; 32],
        };
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let start = initial_pn(bond, t)?;
        assert_eq!(
            initial_pn(bond, t + Duration::from_secs(5))?,
            start + 40_000
        );
        assert!(start < 1 << 47);
        assert_eq!(initial_pn(Bond { version: 2, ..bond }, t)?, 1);
        assert_eq!(
            initial_pn(
                Bond {
                    product: 0x02e3,
                    ..bond
                },
                t
            )?,
            1
        );
        Ok(())
    }

    #[test]
    fn packet_numbers_are_per_session_and_priority_and_cannot_disappear() {
        let mut c = Client::new([2; 6], Link::Encrypted);
        let pn = |tid, value| Some(wire::PacketNumber { tid, value });
        assert!(!c.fresh(pn(0, 0)));
        assert!(c.fresh(pn(0, 1)));
        assert!(c.fresh(pn(1, 1)));
        assert!(!c.fresh(pn(0, 1)));
        assert!(c.fresh(pn(0, 1 << 40)));
        assert!(!c.fresh(pn(0, 2)));
        assert!(!c.fresh(None));
        assert!(Client::new([2; 6], Link::Encrypted).fresh(pn(0, 1)));
    }

    #[test]
    fn only_a_matching_bond_can_program_the_radio_key() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            for (version, fingerprint, accepted) in
                [(1, [1; 32], false), (2, [2; 32], false), (2, [1; 32], true)]
            {
                s.event(&pkt(0, &[]))?;
                s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
                // The exchange tests independently prove the Finished MAC.
                let ep = s
                    .clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                let bond = Bond {
                    issuer: crate::trust::Issuer::Microsoft,
                    version,
                    fingerprint,
                    vendor: 0x045e,
                    product: 0x02d1,
                };
                ep.key = Some((LinkKey::new([0x55; 16]), 3, bond));
                writes.try_iter().for_each(drop);
                s.event(&pkt(0x88, &[]))?;
                let out: Vec<_> = writes.try_iter().collect();
                assert_eq!(
                    out.iter().any(|p| p.get(8..24) == Some(&[0x55; 16])),
                    accepted
                );
                assert_eq!(
                    out.iter()
                        .any(|p| p.get(60..66) == Some(&[6, SYSTEM, 3, 2, 1, 0])),
                    accepted
                );
                assert_eq!(s.clients.0.contains_key(&1), accepted);
            }
            Ok(())
        })
    }

    pub(super) fn command(s: &mut Session<Radio>, request: &str) -> io::Result<String> {
        let mut reply = Vec::new();
        s.adapter_command(request, Instant::now(), &mut reply)?;
        Ok(String::from_utf8(reply).unwrap())
    }

    #[test]
    fn device_targets_distinguish_slots_from_numeric_ids() {
        use DeviceTarget::*;
        for slot in 1..=MAX_SLOTS {
            assert!(matches!(DeviceTarget::parse(&slot.to_string()), Some(Slot(id)) if id == slot));
        }
        assert!(matches!(
            DeviceTarget::parse("000000000001"),
            Some(Device([0, 0, 0, 0, 0, 1]))
        ));
        for value in [
            "",
            "0",
            "17",
            "256",
            "001",
            "+1",
            "-1",
            "1 ",
            "1.0",
            "abcdef12345",
            "é1234567890",
        ] {
            assert!(DeviceTarget::parse(value).is_none(), "{value:?}");
        }
    }

    #[test]
    #[ignore = "requires Linux Unix socket writes"]
    fn linux_status_pair_wait_joins_verification_and_reports_success() -> io::Result<()> {
        use std::io::Read;
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            command(&mut s, "pair")?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            let deadline = s.pair.until;
            let (peer, mut reader) = UnixStream::pair()?;
            reader.set_nonblocking(true)?;
            s.wait_for_pairing(Instant::now(), peer)?;
            assert_eq!(s.pair.until, deadline);
            assert!(s.pair.opened_at.is_none());
            s.event(&pkt(0, &[]))?;
            s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
            let bond = s.bonds.credential([2; 6]).unwrap();
            assert!(s.bonds.authorize([2; 6], bond, Instant::now())?);
            // Saving the bond consumed the invitation. Lose the confirmation
            // and verify the same waiter survives until the retry delivers input.
            s.clients.0.get_mut(&1).unwrap().link =
                Link::key_installed(3, Instant::now() - Duration::from_secs(5));
            s.tick()?;
            assert_eq!(s.pair.until, deadline);
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Verifying));
            let info = b"INFO Pairing saved. Waiting for the controller to reconnect.\n";
            let mut message = vec![0; info.len()];
            reader.read_exact(&mut message)?;
            assert_eq!(message, info);
            assert_eq!(
                reader.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            s.event(&pkt(0, &[]))?;
            s.event(&pkt(0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
            assert!(s.bonds.authorize([2; 6], bond, Instant::now())?);
            let client = s.clients.0.get_mut(&1).unwrap();
            client.link = Link::key_installed(3, Instant::now());
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
            assert_eq!(
                reader.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            s.event(&pkt(0x4188, &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE)))?;
            assert_eq!(
                reader.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            s.event(&pkt(0x4188, &gip::packet(0x20, 0, 1, &[0; 14])))?;
            let mut reply = String::new();
            reader.read_to_string(&mut reply)?;
            assert_eq!(reply, "OK Paired Xbox One Wireless Controller in slot 1.");
            Ok(())
        })
    }

    #[test]
    fn pairing_feedback_tracks_only_the_invited_device() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[4; 6]]));
            s.pair.until = Instant::now();
            s.tick()?;
            assert_eq!(s.pair.feedback, None);
            command(&mut s, "pair")?;
            s.pair.until = Instant::now();
            s.tick()?;
            assert_eq!(s.pair.feedback, Some(PairingFeedback::TimedOut));

            command(&mut s, "pair")?;
            assert_eq!(s.pair.feedback, None);
            s.event(&pkt(0x70, &[0x70, 1]))?;
            s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
            s.remove(2, "other player left")?;
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Verifying));
            s.pair.until = Instant::now();
            s.tick()?;
            assert_eq!(s.pair.feedback, Some(PairingFeedback::TimedOut));

            command(&mut s, "pair")?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            s.event(&pkt(0, &[]))?;
            s.link_lost(1, "link lost")?;
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Verifying));
            s.event(&pkt(0, &[]))?;
            assert!(s.clients.0.contains_key(&1));
            command(&mut s, "pair")?;
            assert!(!s.bonds.admits([2; 6], Instant::now()));
            assert!(s.clients.0.is_empty());
            s.event(&pkt(0, &[]))?;
            assert!(s.clients.0.is_empty());
            Ok(())
        })
    }

    #[test]
    fn stopping_pairing_cancels_only_unfinished_enrollment() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[4; 6]]));
            let request = pkt(0x70, &[0x70, 1]);
            let associate = pkt(0, &[]);
            let scan = s.pair.next_scan;
            assert_eq!(
                command(&mut s, "pair --stop")?,
                "OK Pairing already stopped."
            );
            assert_eq!(s.pair.next_scan, scan);
            assert!(command(&mut s, "pair")?.contains("pair --stop"));
            s.pair.next_scan = Some(Instant::now());
            s.tick()?;
            writes.try_iter().for_each(drop);
            assert_eq!(command(&mut s, "pair --stop")?, "OK Pairing stopped.");
            let view = s.snapshot(Instant::now());
            assert!(!view.pairing && view.pairing_seconds == 0);
            let beacon = writes
                .try_iter()
                .find(|p| p[4..8] == 0x41c000u32.to_le_bytes())
                .unwrap();
            assert_eq!((beacon[74], beacon[78]), (0, 36));
            writes.try_iter().for_each(drop);
            s.event(&request)?;
            s.event(&associate)?;
            assert!(s.clients.0.is_empty());
            assert_eq!(
                command(&mut s, "pair --stop")?,
                "OK Pairing already stopped."
            );
            assert!(writes.try_recv().is_err());

            s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
            for associated in [false, true] {
                command(&mut s, "pair")?;
                s.event(&request)?;
                if associated {
                    s.event(&associate)?;
                    assert!(s.clients.0.contains_key(&1));
                }
                assert_eq!(command(&mut s, "pair --stop")?, "OK Pairing stopped.");
                assert_eq!(s.pair.feedback, Some(PairingFeedback::Cancelled));
                s.event(&associate)?;
                assert_eq!(s.clients.0.len(), 1);
                assert!(s.clients.0[&2].connected());
                assert!(s.bonds.admits([4; 6], Instant::now()));
            }
            // The invitation is consumed before the last verification step.
            let mac = [4; 6];
            let bond = s.bonds.credential(mac).unwrap();
            s.pair.verify(mac, s.bonds.invite(mac, Instant::now()));
            assert!(s.bonds.authorize(mac, bond, Instant::now())?);
            assert_eq!(command(&mut s, "pair --stop")?, "OK Pairing stopped.");
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Cancelled));
            assert!(s.clients.0[&2].connected());

            // A renewed invitation for an existing bond must not evict that player.
            s.pair.verify(mac, s.bonds.invite(mac, Instant::now()));
            assert_eq!(command(&mut s, "pair --stop")?, "OK Pairing stopped.");
            assert!(s.clients.0[&2].connected());
            assert!(!writes.try_iter().any(|p| p[2..4] == [0xe0, 0x51]));

            s.pair.verify(mac, s.bonds.invite(mac, Instant::now()));
            assert!(s.bonds.authorize(mac, bond, Instant::now())?);
            s.remove(2, "encryption confirmation timed out")?;
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Failed));
            Ok(())
        })
    }

    #[test]
    fn software_pairing_and_targeted_unpair_survive_restart() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-pair-{}", crate::hex(&salt)));
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let pkt = controller_packets(ap);
            let now = Instant::now();
            let mut s = Session::new(radio, false, now, Bonds::load(&dir, ap)?);
            assert_eq!(command(&mut s, "paired")?, "OK No paired devices.");
            assert!(command(&mut s, "pair")?.starts_with("OK "));
            let deadline = s.pair.until;
            assert!(s.pair.accepts(Instant::now()));
            s.event(&[0, 0, 0x40, 8, 0, 0, 0, 0])?;
            assert_eq!(s.pair.until, deadline);
            s.event(&pkt(0x70, &[0x70, 1]))?;
            assert!(s.pair.opened_at.is_none());
            s.event(&pkt(0, &[]))?;
            let bond = Bond {
                issuer: crate::trust::Issuer::Microsoft,
                version: 2,
                vendor: 0x045e,
                product: 0x02ea,
                fingerprint: [7; 32],
            };
            assert!(s.bonds.authorize([2; 6], bond, Instant::now())?);
            assert!(command(&mut s, "unpair 1")?.starts_with("ERR "));
            s.clients.0.get_mut(&1).unwrap().link = Link::Encrypted;
            s.pair.finish(PairingFeedback::Paired {
                name: "Xbox One S Wireless Controller".into(),
                slot: 1,
            });
            for mac in [[4; 6], [0xab; 6]] {
                s.bonds.invite(mac, now);
                assert!(s.bonds.authorize(mac, bond, now)?);
            }
            s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
            let list = command(&mut s, "paired")?;
            assert!(
                list.contains("020202020202  slot 1") && list.contains("abababababab  offline")
            );
            assert!(list.contains("Xbox One S Wireless Controller"));
            writes.try_iter().for_each(drop);
            for request in [
                "unpair 3",
                "unpair 1 2",
                "unpair 000000000001",
                "unpair +20202020202",
                "unpair 060606060606",
                "pair extra",
            ] {
                assert!(command(&mut s, request)?.starts_with("ERR "));
            }
            // A failed save must leave the selected controller connected.
            let tmp = dir.join(crate::hex(&ap)).with_extension("new");
            std::fs::create_dir(&tmp)?;
            assert!(command(&mut s, "unpair 1")?.starts_with("ERR "));
            assert!(s.clients.0[&1].connected());
            std::fs::remove_dir(tmp)?;
            s.bonds.invite([2; 6], now);
            s.reconnects.lost([2; 6], 1, None);
            assert!(command(&mut s, "unpair ABABABABABAB")?.starts_with("OK "));
            assert!(matches!(
                s.pair.feedback,
                Some(PairingFeedback::Paired { .. })
            ));
            assert!(writes.try_recv().is_err());
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            let client = s.clients.0.get_mut(&1).unwrap();
            for (index, layout) in [
                (0, metadata::Layout::Gamepad),
                (1, metadata::Layout::Arcade),
                (2, metadata::Layout::Wheel),
            ] {
                let mut pad = Pad::recording(metadata::Profile { layout, ..profile });
                if layout == metadata::Layout::Wheel {
                    pad.wheel = Some(crate::wheel::Wheel::new(1, 2, now));
                }
                client.endpoints.entry(index).or_default().pad = Some(pad);
            }
            assert_eq!(command(&mut s, "unpair 1")?, "OK Unpaired 020202020202");
            assert!(s.pair.feedback.is_none());
            assert!(command(&mut s, "unpair 1")?.starts_with("ERR "));
            let packets: Vec<_> = writes.try_iter().collect();
            for (p, expected) in packets.iter().zip([
                gip::packet(9, 0, 1, &stop_rumble()),
                gip::packet(9, 1, 1, &[0, 0]),
                gip::packet(10, 2, 1, &[3, 0, 0]),
                gip::packet(5, SYSTEM | 2, 1, &[5]),
            ]) {
                assert_eq!(p.get(60..60 + expected.len()), Some(expected.as_slice()));
                assert_eq!(&p[36..42], &[2; 6]);
            }
            let leave = wire::frame(0xa0, ap, [2; 6], &[1, 0]);
            assert_eq!(packets[4].get(24..24 + leave.len()), Some(leave.as_slice()));
            assert!(s.reconnects.0.is_empty());
            s.event(&pkt(0, &[]))?;
            assert_eq!(s.clients.0.len(), 1);
            assert_eq!(s.clients.0[&2].mac, [4; 6]);
            let saved = Bonds::load(&dir, ap)?;
            assert_eq!(saved.paired().keys().copied().collect::<Vec<_>>(), [[4; 6]]);
            // Move the remaining controller to the highest slot and reuse its old slot.
            let other = s.clients.0.remove(&2).unwrap();
            s.clients.0.insert(16, other);
            let numeric = [0, 0, 0, 0, 0, 2];
            s.bonds.invite(numeric, now);
            assert!(s.bonds.authorize(numeric, bond, now)?);
            s.clients.0.insert(2, Client::new(numeric, Link::Encrypted));
            assert_eq!(command(&mut s, "unpair 16")?, "OK Unpaired 040404040404");
            assert!(s.clients.0[&2].connected());
            assert_eq!(
                command(&mut s, "unpair 000000000002")?,
                "OK Unpaired 000000000002"
            );
            assert!(s.clients.0.is_empty());
            command(&mut s, "pair")?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            s.event(&pkt(0, &[]))?;
            assert_eq!(s.clients.existing_slot([2; 6]), Some(1));
            Ok(())
        })?;
        std::fs::remove_dir_all(dir)
    }

    #[test]
    fn unknown_peer_needs_an_open_window_and_matching_pair_request() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([]));
            let assoc = pkt(0, &[]);
            let pair = pkt(0x70, &[0x70, 1]);
            s.event(&pair)?;
            s.event(&assoc)?;
            assert!(s.clients.0.is_empty());
            s.event(&[0, 0, 0x40, 8, 0, 0, 0, 0])?;
            s.event(&assoc)?;
            assert!(s.clients.0.is_empty());
            s.event(&pair)?;
            let mut other = assoc.clone();
            other[46] = 4;
            s.event(&other)?;
            assert!(s.clients.0.is_empty());
            s.event(&assoc)?;
            assert_eq!(s.clients.0.len(), 1);
            writes.try_iter().for_each(drop);
            s.event(&assoc)?;
            assert!(writes.try_recv().is_err());
            Ok(())
        })
    }

    fn controller_packet(ap: Mac, slot: u8, kind: u16, body: &[u8]) -> Vec<u8> {
        let mut bytes = wire::tests::incoming(slot, [slot * 2; 6], kind, body, false);
        bytes[40..46].copy_from_slice(&ap);
        if kind == 0x4188 {
            bytes[6] |= 1; // Adapter successfully decrypted the frame.
        }
        bytes
    }

    pub(super) fn controller_packets(ap: Mac) -> impl Fn(u16, &[u8]) -> Vec<u8> {
        move |kind, body| controller_packet(ap, 1, kind, body)
    }

    #[test]
    fn queued_input_preserves_taps_and_yields_to_maintenance() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let ap = radio.mac;
            let profile = metadata::profile(&metadata::SAMPLE, (0x045e, 0x02d1), (1, 0)).unwrap();
            let mut s = Session::new(
                radio,
                false,
                Instant::now(),
                Bonds::fixture([[2; 6], [4; 6]]),
            );
            for slot in [1, 2] {
                let read = Instant::now() - Duration::from_millis(5);
                s.handle(Some(Event::Associate([slot * 2; 6])), read)?;
                let client = s.clients.0.get_mut(&slot).unwrap();
                client.link = Link::Encrypted;
                client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
            }
            let (tx, rx) = mpsc::channel();
            let packet = |slot, sequence, button| {
                let mut input = [0; 14];
                input[0] = button;
                Packet {
                    received: Instant::now() - Duration::from_millis(3),
                    data: controller_packet(
                        ap,
                        slot,
                        0x4188,
                        &gip::packet(0x20, 0, sequence, &input),
                    ),
                }
            };
            let later = Instant::now() + Duration::from_secs(60);
            for p in [
                packet(2, 1, 0x20),
                packet(1, 1, 0x10),
                packet(1, 2, 0),
                packet(2, 2, 0),
            ] {
                tx.send(Ok(p)).unwrap();
            }
            s.dispatch(packet(1, 1, 0x10), &rx, later)?;
            for (slot, key) in [
                (1, evdev::KeyCode::BTN_SOUTH),
                (2, evdev::KeyCode::BTN_EAST),
            ] {
                let client = s.clients.0.get_mut(&slot).unwrap();
                let delay = client.wireless(Instant::now()).driver_delay.unwrap();
                assert_eq!(delay.samples, 2); // The duplicate press did not count.
                assert!(delay.p50_us >= 3000);
                let pad = client.endpoints.get_mut(&0).unwrap().pad.as_mut().unwrap();
                let values: Vec<_> = pad
                    .take_events()
                    .iter()
                    .filter(|e| e.code() == key.0)
                    .map(|e| e.value())
                    .collect();
                assert_eq!(values, [1, 0]);
            }

            // A due audio tick and the per-turn packet limit both leave the
            // next packet in the queue, even if the producer never goes idle.
            for seq in 3..=3 + MAX_SLOTS {
                tx.send(Ok(packet(1, seq, 0))).unwrap();
            }
            s.dispatch(packet(2, 3, 0), &rx, Instant::now())?;
            assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
            s.dispatch(rx.try_recv().unwrap()?, &rx, later)?;
            assert_eq!(rx.try_iter().count(), 1);
            tx.send(Err(io::Error::from_raw_os_error(nix::libc::ENODEV)))
                .unwrap();
            let error = s.dispatch(packet(2, 4, 0), &rx, later).unwrap_err();
            assert!(crate::usb::disconnected(&error));
            Ok(())
        })
    }

    fn pair_until_metadata(s: &mut Session<Radio>, hello: &[u8]) -> io::Result<()> {
        let pkt = controller_packets(s.r.mac);
        command(s, "pair")?;
        s.event(&pkt(0x70, &[0x70, 1]))?;
        s.event(&pkt(0, &[]))?;
        s.event(&pkt(0x88, hello))
    }

    #[test]
    fn corrected_initial_metadata_advances_to_authentication() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([]));
            let hello = hello(0, 0x045e, 0x0b12, [5, 23, 0, 0]);
            pair_until_metadata(&mut s, &hello)?;
            let invalid = metadata::gamepad_example((5, 23), 14, true);
            s.event(&pkt(0x88, &gip::packet(4, SYSTEM, 2, &invalid)))?;
            let ep = &s.clients.0[&1].endpoints[&0];
            assert!(ep.request.is_some() && ep.start_request.is_none());
            s.event(&pkt(0x88, &hello))?;
            let corrected = metadata::gamepad_example((5, 23), 32, true);
            s.event(&pkt(0x88, &gip::packet(4, SYSTEM, 3, &corrected)))?;
            s.event(&pkt(0x88, &gip::packet(3, SYSTEM, 4, &[0x80])))?;
            let ep = &s.clients.0[&1].endpoints[&0];
            assert!(ep.request.is_none() && ep.security.is_some());
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Verifying));
            Ok(())
        })
    }

    #[test]
    fn rejected_initial_metadata_exhausts_the_original_request() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([]));
            pair_until_metadata(&mut s, &hello(0, 0x045e, 0x0b12, [5, 23, 0, 0]))?;
            let invalid = metadata::gamepad_example((5, 23), 14, true);
            s.event(&pkt(0x88, &gip::packet(4, SYSTEM, 2, &invalid)))?;
            let client = s.clients.0.get_mut(&1).unwrap();
            client.endpoints.get_mut(&0).unwrap().request = Some(expired_request());
            s.event(&pkt(0x88, &gip::packet(4, SYSTEM, 3, &invalid)))?;
            s.tick()?;
            assert!(s.clients.0.is_empty());
            assert!(!s.bonds.admits([2; 6], Instant::now()));
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Failed));
            Ok(())
        })
    }

    #[test]
    fn unbound_primary_fails_only_its_own_pairing() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let pkt = controller_packets(radio.mac);
            let unknown = metadata::class_example("Vendor.Unknown", &[], &[], &[]);
            for protected in [true, false] {
                let bonds = Bonds::fixture([[2; 6], [4; 6]]);
                let mut s = Session::new(radio, false, Instant::now(), bonds);
                s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
                pair_until_metadata(&mut s, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]))?;
                if protected {
                    let bond = s.bonds.credential([2; 6]).unwrap();
                    assert!(s.bonds.authorize([2; 6], bond, Instant::now())?);
                    s.clients.0.get_mut(&1).unwrap().link = Link::key_installed(3, Instant::now());
                    s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
                }
                let kind = if protected { 0x4188 } else { 0x88 };
                s.event(&pkt(kind, &gip::packet(4, SYSTEM, 2, &unknown)))?;
                let view = s.snapshot(Instant::now());
                assert_eq!(view.pairing_feedback, Some(PairingFeedback::Failed));
                assert_eq!(view.connected, 1);
                assert_eq!(
                    view.offline[0].history.recent_disconnects[0].reason,
                    "unsupported primary device class"
                );
                assert!(!s.clients.0.contains_key(&1) && s.clients.0[&2].connected());
                assert!(!s.bonds.invited([2; 6], Instant::now()));
                assert!(s.bonds.credential([2; 6]).is_some());
            }
            Ok(())
        })
    }

    #[test]
    fn impossible_share_layout_never_completes_pairing() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            pair_until_metadata(&mut s, &hello(0, 0x045e, 0x0b12, [5, 23, 0, 0]))?;
            let client = s.clients.0.get_mut(&1).unwrap();
            client.link = Link::key_installed(3, Instant::now());
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
            let metadata = metadata::gamepad_example((5, 23), 14, true);
            s.event(&pkt(0x4188, &gip::packet(4, SYSTEM, 2, &metadata)))?;
            let view = s.snapshot(Instant::now());
            assert_eq!(view.connected, 0);
            assert!(!matches!(
                view.pairing_feedback,
                Some(PairingFeedback::Paired { .. })
            ));
            Ok(())
        })
    }

    #[test]
    fn initial_input_failure_disassociates_only_the_affected_controller() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mac = [2; 6];
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([mac, [4; 6]]));
            s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
            let mut client = Client::new(mac, Link::Encrypted);
            let identity = Identity::parse(&[0; 28]).unwrap();

            // Force Pad::create to return an error before opening /dev/uinput.
            let profile = metadata::Profile {
                layout: metadata::Layout::Unbound,
                ..metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
            };
            for index in [1, 0] {
                let ep = client.endpoints.entry(index).or_default();
                ep.identity = Some(identity);
                ep.protected = true;
                let route = Route {
                    id: 1,
                    index,
                    transmit: &|_, _| Ok(()),
                };
                ep.bind_pad(identity, profile, None, &route);
                assert!(ep.pad.is_none());
                if index != 0 {
                    assert!(ep.retirement.is_none() && client.connected());
                }
            }
            assert!(matches!(client.retirement(), Some(Retirement::InputFailed)));
            s.clients.0.insert(1, client);
            writes.try_iter().for_each(drop);
            s.tick()?;
            let leave = wire::frame(0xa0, s.r.mac, mac, &[1, 0]);
            assert!(
                writes
                    .try_iter()
                    .any(|p| p.get(24..24 + leave.len()) == Some(&leave))
            );
            let view = s.snapshot(Instant::now());
            assert_eq!(
                view.offline[0].history.recent_disconnects[0].reason,
                "Linux input device failed"
            );
            assert!(s.bonds.credential(mac).is_some());
            assert!(s.reconnects.0.is_empty());
            assert!(!s.clients.0.contains_key(&1) && s.clients.0[&2].connected());
            Ok(())
        })
    }

    #[test]
    fn usb_disconnect_during_input_recovery_reaches_adapter() {
        let mut pad = Pad::recording(metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap());
        pad.fail_device();
        let mut client = Client::new([2; 6], Link::Encrypted);
        client.endpoints.entry(0).or_default().pad = Some(pad);
        let error = client
            .tick(
                1,
                &|_, _| Err(io::Error::from_raw_os_error(nix::libc::ENODEV)),
                &mut TriggerTest::new(false),
                &Bonds::fixture([client.mac]),
            )
            .unwrap_err();
        assert!(crate::usb::disconnected(&error));
    }

    #[test]
    fn uinput_rebuild_restores_combined_state_without_replaying_old_presses() -> io::Result<()> {
        use evdev::{AbsoluteAxisCode as Axis, AbsoluteAxisEvent, KeyCode as Key, KeyEvent};
        let profile = metadata::Profile {
            paddles: Some(metadata::Paddles::Separate),
            overflow_share: true,
            overflow_max: 18,
            ..metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
        };
        let mut main = [0; 14];
        main[0] = 0x10;
        main[6..8].copy_from_slice(&12500i16.to_le_bytes());
        let mut split = [0; 17];
        split[14] = 1;
        let mut share = [0; 18];
        share[17] = 1;

        // A main report, a Guide change and a feedback poll can each be the
        // first operation to discover a failed uinput handle.
        for fault in [
            Some(gip::packet(0x20, 0, 5, &[0; 14])),
            Some(gip::packet(7, SYSTEM, 5, &[0, 0x5b])),
            None,
        ] {
            let mut peer = Client::new([2; 6], Link::Encrypted);
            let ep = peer.endpoints.entry(0).or_default();
            ep.identity = Identity::parse(&[0; 28]);
            ep.record_input = true;
            ep.pad = Some(Pad::recording(profile));
            let mut test = TriggerTest::new(false);
            let tx = |_: &[u8], _| Ok(());
            for report in [
                gip::packet(0x20, 0, 1, &main),
                gip::packet(7, SYSTEM, 2, &[1, 0x5b]),
                gip::packet(0x0c, 0, 3, &split),
                gip::packet(0x26, 0, 4, &share),
            ] {
                peer.receive(1, &report, &tx, &mut test)?;
            }
            let pad = peer.endpoints.get_mut(&0).unwrap().pad.as_mut().unwrap();
            let last_activity = pad.last_activity().unwrap();
            pad.fail_device();
            if let Some(report) = &fault {
                peer.receive(1, report, &tx, &mut test)?;
            } else {
                peer.tick(1, &tx, &mut test, &Bonds::fixture([peer.mac]))?;
            }
            let main_released = fault.as_ref().is_some_and(|r| r[0] == 0x20);
            let guide_released = fault.as_ref().is_some_and(|r| r[0] == 7);
            let pad = peer.endpoints.get_mut(&0).unwrap().pad.as_mut().unwrap();
            let events = pad.take_events();
            let pressed = |key| events.contains(&*KeyEvent::new(key, 1));
            assert_eq!(pressed(Key::BTN_SOUTH), !main_released);
            assert_eq!(pressed(Key::BTN_MODE), !guide_released);
            assert!(pressed(Key::KEY_RECORD) && pressed(Key(0x225)));
            assert_eq!(
                events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_X, 12500)),
                !main_released
            );
            assert_eq!(pad.profile_slot(), Some(0));
            assert_eq!(pad.last_activity(), Some(last_activity));
            assert_eq!(
                peer.wireless(Instant::now()).input_reports,
                1 + u64::from(main_released)
            );
        }
        Ok(())
    }

    #[test]
    fn failed_uinput_is_isolated_and_rebuilt_once() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let pkt = controller_packets(ap);
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            let mut s = Session::new(
                radio,
                false,
                Instant::now(),
                Bonds::fixture([[2; 6], [4; 6]]),
            );
            let mut other = Client::new([4; 6], Link::Encrypted);
            other.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
            s.clients.0.insert(2, other);
            let mut data = [0; 14];
            data[0] = 0x10;
            let input = gip::packet(0x20, 0, 3, &data);
            let guide = gip::packet(7, SYSTEM, 4, &[1, 0x5b]);
            for (seq, fault) in (1u8..).zip([Some(&input), Some(&guide), None]) {
                let mut client = Client::new([2; 6], Link::Encrypted);
                let ep = client.endpoints.entry(0).or_default();
                ep.identity = Identity::parse(&hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])[4..]);
                ep.record_input = true;
                let mut pad = Pad::recording(profile);
                pad.fail_device();
                ep.pad = Some(pad);
                s.clients.0.insert(1, client);
                let other_input = |s: &mut Session<Radio>, down: bool| {
                    let report = gip::packet(
                        0x20,
                        0,
                        2 * seq - u8::from(down),
                        if down { &data } else { &[0; 14] },
                    );
                    s.event(&controller_packet(ap, 2, 0x4188, &report))
                };
                other_input(&mut s, true)?;
                writes.try_iter().for_each(drop);
                if let Some(report) = fault {
                    s.event(&pkt(0x4188, report))?;
                } else {
                    s.tick()?;
                }
                let stop = gip::packet(9, 0, 1, &stop_rumble());
                assert!(
                    writes
                        .try_iter()
                        .any(|p| p.get(60..60 + stop.len()) == Some(&stop))
                );
                if fault.is_none() {
                    s.event(&pkt(0x4188, &input))?;
                }
                let ep = s
                    .clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                let key = if fault == Some(&guide) {
                    evdev::KeyCode::BTN_MODE
                } else {
                    evdev::KeyCode::BTN_SOUTH
                };
                let pad = ep.pad.as_mut().unwrap();
                assert!(
                    pad.take_events()
                        .iter()
                        .any(|e| e.code() == key.0 && e.value() == 1)
                );
                pad.fail_device();
                ep.next_rumble = None;
                s.tick()?;
                assert!(!s.clients.0.contains_key(&1));
                other_input(&mut s, false)?;
                let other = s
                    .clients
                    .0
                    .get_mut(&2)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                let events = other.pad.as_mut().unwrap().take_events();
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e.code() == evdev::KeyCode::BTN_SOUTH.0)
                        .map(|e| e.value())
                        .collect::<Vec<_>>(),
                    [1, 0]
                );
            }
            Ok(())
        })
    }

    #[test]
    fn multiplayer_reconnect_keeps_each_input_device_and_releases_held_controls() -> io::Result<()>
    {
        use evdev::KeyCode;
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let ap = radio.mac;
            let mut s = Session::new(
                radio,
                false,
                Instant::now(),
                Bonds::fixture([[2; 6], [4; 6], [6; 6]]),
            );
            let packet = |slot, kind, body: &[u8]| controller_packet(ap, slot, kind, body);
            let encrypt = |s: &mut Session<Radio>, slot| -> io::Result<()> {
                s.event(&packet(slot, 0, &[]))?;
                assert_eq!(s.clients.0[&slot].mac, [slot * 2; 6]);
                s.event(&packet(slot, 0x88, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0])))?;
                let client = s.clients.0.get_mut(&slot).unwrap();
                client.link = Link::key_installed(3, Instant::now());
                client.endpoints.get_mut(&0).unwrap().record_input = true;
                s.event(&packet(slot, 0x70, &wire::ENCRYPT_CONFIRM))?;
                assert!(s.clients.0[&slot].endpoints[&0].pad.is_none());
                Ok(())
            };
            let connect = |s: &mut Session<Radio>, slot| -> io::Result<()> {
                encrypt(s, slot)?;
                s.event(&packet(
                    slot,
                    0x4188,
                    &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE),
                ))
            };
            for slot in [1, 2] {
                connect(&mut s, slot)?;
                let mut held = [0; 14];
                held[0] = 0x10 << (slot - 1);
                s.event(&packet(slot, 0x4188, &gip::packet(0x20, 0, 3, &held)))?;
            }
            s.event(&[0, 0, 0xe0, 8, 1, 0, 0, 0, 0])?;
            assert!(s.clients.0[&2].connected());
            let snapshot = s.snapshot(Instant::now());
            assert_eq!(snapshot.offline.len(), 1);
            let dropped = &snapshot.offline[0].history.recent_disconnects[0];
            assert_eq!(dropped.reason, "adapter reported link loss");
            assert!(dropped.report_age_ms.is_some());
            // Exhaust a protected metadata request before retrying. The
            // original input handle and deadline must survive the failure.
            let deadline = s.reconnects.0[0].pad.as_ref().unwrap().until;
            encrypt(&mut s, 1)?;
            s.clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap()
                .request = Some(expired_request());
            s.tick()?;
            assert!(
                s.last_disconnect
                    .as_ref()
                    .unwrap()
                    .ends_with("(timed out waiting for protected metadata)")
            );
            assert_eq!(s.reconnects.0[0].pad.as_ref().unwrap().until, deadline);
            assert!(s.clients.0[&2].connected());
            s.event(&packet(2, 0x4188, &gip::packet(3, SYSTEM, 4, &[0])))?;
            assert!(s.clients.0.is_empty());
            // A new player joins while both pads are paused. The original
            // players reconnect in reverse order, with identical metadata.
            let neutral = gip::packet(0x20, 0, 4, &[0; 14]);
            connect(&mut s, 3)?;
            s.event(&packet(3, 0x4188, &neutral))?;
            for (slot, key) in [(2, KeyCode::BTN_EAST), (1, KeyCode::BTN_SOUTH)] {
                connect(&mut s, slot)?;
                let ep = s
                    .clients
                    .0
                    .get_mut(&slot)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                let pad = ep.pad.as_mut().unwrap();
                assert!(pad.last_activity().is_none());
                // The same recording handle contains the old press followed
                // by its release. A new device would have no event history.
                let events = pad.take_events();
                let button: Vec<_> = events
                    .iter()
                    .filter(|e| e.event_type() == evdev::EventType::KEY && e.code() == key.0)
                    .map(|e| e.value())
                    .collect();
                assert_eq!(button, [1, 0]);
                assert!(!s.clients.0[&slot].connected());
                assert_eq!(
                    s.clients.0[&slot]
                        .wireless(Instant::now())
                        .history
                        .reconnects,
                    0
                );
                s.event(&packet(slot, 0x4188, &neutral))?;
                assert!(s.clients.0[&3].connected());
            }
            assert!(s.reconnects.0.is_empty());
            assert_eq!(s.clients.0.len(), 3);
            let view = s.snapshot(Instant::now());
            assert!(view.offline.is_empty());
            let wireless = |index: usize| view.devices[index].wireless.as_ref().unwrap();
            assert_eq!(wireless(0).history.reconnects, 1);
            assert_eq!(wireless(1).history.reconnects, 1);
            assert_eq!(wireless(2).history.reconnects, 0);
            assert_eq!(
                wireless(0).history.recent_disconnects[0].reason,
                "timed out waiting for protected metadata"
            );
            assert_eq!(
                wireless(0).history.recent_disconnects[1].reason,
                "adapter reported link loss"
            );
            let wireless = s.clients.0[&1].wireless(Instant::now());
            assert!(
                wireless
                    .history
                    .last_reconnect
                    .unwrap()
                    .input_gap_ms
                    .is_some()
            );
            assert_eq!(wireless.input_reports, 1);
            assert!(wireless.report_interval_us.is_none());
            // A changed input profile must create a fresh device.
            s.link_lost(2, "test")?;
            s.reconnects.0[0].pad.as_mut().unwrap().pad.profile.share = true;
            connect(&mut s, 2)?;
            let ep = s
                .clients
                .0
                .get_mut(&2)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            assert!(ep.pad.as_mut().unwrap().take_events().is_empty());
            s.link_lost(1, "test")?;
            // A failed START on a reused device preserves the original deadline.
            let until = s.reconnects.0[0].pad.as_ref().unwrap().until;
            connect(&mut s, 1)?;
            let client = s.clients.0.get_mut(&1).unwrap();
            client.endpoints.get_mut(&0).unwrap().start_request = Some(expired_request());
            s.tick()?;
            assert_eq!(s.reconnects.0[0].pad.as_ref().unwrap().until, until);
            // Reservations never reduce capacity when every other slot is in use.
            for id in 4..=MAX_SLOTS {
                s.clients
                    .0
                    .insert(id, Client::new([id + 10; 6], Link::Encrypted));
            }
            assert_eq!(s.clients.slot([8; 6], &s.reconnects), Some(1));
            s.clients.0.retain(|id, _| *id < 4);
            assert_eq!(s.clients.slot([8; 6], &s.reconnects), Some(4));
            let paused = &mut s.reconnects.0[0].pad;
            PausedPad::service(paused, until);
            assert!(paused.is_none());
            assert_eq!(s.clients.slot([8; 6], &s.reconnects), Some(1));
            Ok(())
        })
    }

    #[test]
    fn controller_list_only_includes_ready_primary_controllers() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let now = Instant::now();
            let bonds = Bonds::fixture([[2; 6], [4; 6], [6; 6], [8; 6]]);
            let mut s = Session::new(radio, false, now, bonds);
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            for slot in 1..=4 {
                let mut client = Client::new([slot * 2; 6], Link::Encrypted);
                let primary = client.endpoints.entry(0).or_default();
                let mut pad = Pad::recording(profile);
                match slot {
                    1 => primary.start_request = Some(expired_request()),
                    2 => client.link = Link::open(now),
                    3 => pad.profile.layout = metadata::Layout::Headset,
                    _ => primary.name = "Ready".into(),
                }
                primary.pad = Some(pad);
                let accessory = client.endpoints.entry(1).or_default();
                accessory.pad = Some(Pad::recording(profile));
                accessory.name = "Chatpad".into();
                s.clients.0.insert(slot, client);
            }
            s.bonds.global_rumble = false;
            s.read_only = true;
            writes.try_iter().for_each(drop);
            let reply = command(&mut s, "controllers")?;
            let list: ControllerList = serde_json::from_str(reply.strip_prefix("OK ").unwrap())?;
            assert_eq!(list.driver_version.as_deref(), Some(crate::VERSION));
            assert!(!reply.contains("fingerprint"));
            assert!(list.read_only && !list.global_rumble);
            let saved = list.paired.unwrap();
            assert_eq!(saved.len(), 4);
            assert!(matches!(saved[0].state, PairedState::Pending));
            assert!(matches!(saved[3].state, PairedState::Connected(4)));
            assert!(saved.iter().all(|d| d.chatpad.is_none()));
            assert_eq!(list.controllers.len(), 1);
            let controller = &list.controllers[0];
            assert_eq!(controller.slot, 4);
            assert_eq!(controller.id, [8; 6]);
            assert_eq!(controller.name, "Ready");
            assert_eq!(controller.rumble, Some(true));
            assert_eq!(controller.accessories, ["Chatpad"]);
            assert!(!controller.checking);
            assert!(controller.led);
            assert!(writes.try_recv().is_err());
            let public = serde_json::to_value(s.snapshot(now))?;
            assert!(
                public["devices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|d| d.get("id").is_none())
            );
            s.clients.0.remove(&4);
            let list = s.controllers(now);
            assert!(list.controllers.is_empty());
            assert!(matches!(
                list.paired.unwrap()[3].state,
                PairedState::Offline
            ));
            Ok(())
        })
    }

    #[test]
    fn accessory_power_needs_fresh_use_and_stops_on_disconnect() -> io::Result<()> {
        use crate::audio::{Action, Audio, INTERVAL};
        use std::cell::RefCell;

        let writes = RefCell::new(Vec::new());
        let route = Route {
            id: 1,
            index: 0,
            transmit: &|data, _| {
                writes.borrow_mut().push(data.to_vec());
                Ok(())
            },
        };
        // Use an unrelated mono endpoint, including the standalone case.
        let bonds = Bonds::fixture([[2; 6]]);
        for index in [0, 6] {
            let mut client = Client::new([2; 6], Link::Encrypted);
            client.endpoints.entry(0).or_default().protected = true;
            let now = Instant::now();
            let (read, mut speaker) = crate::audio::audio_pipe()?;
            let mut audio = Audio::new(&[0, 5], (1, 2), now).unwrap();
            audio.tick(now)?;
            audio.control(&[2, 0, 5], now);
            audio.control(&[3, 0, 60, 50, 90, 0, 0, 0], now);
            audio.attach_test_pipes(None, Some(read), now);
            let ep = client.endpoints.entry(index).or_default();
            ep.protected = true;
            ep.audio = Some(audio);
            let render = |client: &mut Client, at| -> io::Result<()> {
                let ep = client.endpoints.get_mut(&index).unwrap();
                assert!(matches!(
                    ep.audio.as_mut().unwrap().tick(at)?,
                    Some(Action::Render(_))
                ));
                Ok(())
            };
            render(&mut client, now)?;
            client.refresh_power(&route, &bonds, now)?;
            assert!(writes.borrow().is_empty(), "generated silence");
            let start = now + INTERVAL;
            // Simulate twenty minutes of playback with untouched controls.
            for second in 0..=1200 {
                let at = start + Duration::from_secs(second);
                speaker.write_all(&[1; 256])?;
                render(&mut client, at)?;
                client.refresh_power(&route, &bonds, at)?;
                if second % 60 == 0 {
                    let seq = (1 + second / 60) as u8;
                    assert_eq!(writes.take(), [vec![5, SYSTEM, seq, 1, 3]]);
                } else {
                    assert!(writes.borrow().is_empty());
                }
            }
            let later = start + Duration::from_secs(1260);
            client.refresh_power(&route, &bonds, later)?;
            assert!(writes.borrow().is_empty(), "stale activity");
            if index != 0 {
                speaker.write_all(&[2; 256])?;
                render(&mut client, later)?;
                client.receive(
                    1,
                    &[3, SYSTEM | index, 1, 1, 0],
                    route.transmit,
                    &mut TriggerTest::new(false),
                )?;
                client.refresh_power(&route, &bonds, later)?;
            }
            assert!(writes.borrow().is_empty());
        }
        Ok(())
    }

    #[test]
    fn accessory_power_counts_delivered_inputs_only_on_a_ready_link() -> io::Result<()> {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let bonds = Bonds::fixture([client.mac]);
        let primary = client.endpoints.entry(0).or_default();
        primary.protected = true;
        primary.start_request = Some(RequestTimer::new(Instant::now()));
        let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let ep = client.endpoints.entry(3).or_default();
        ep.protected = true;
        ep.pad = Some(Pad::recording(profile));
        let (hid, _reader) = crate::hid::Hid::test_pair()?;
        let ep = client.endpoints.entry(4).or_default();
        ep.protected = true;
        ep.hid = Some(hid);
        let mut test = TriggerTest::new(false);
        let writes = std::cell::RefCell::new(Vec::new());
        let tx = |data: &[u8], _| {
            writes.borrow_mut().push(data.to_vec());
            Ok(())
        };
        client.receive(1, &gip::packet(0x20, 3, 1, &[0; 14]), &tx, &mut test)?;
        client.receive(1, &gip::packet(0x0b, SYSTEM | 4, 1, &[0]), &tx, &mut test)?;
        assert!(!client.endpoints[&3].accessory_used(3, client.associated));
        assert!(!client.endpoints[&4].accessory_used(4, client.associated));
        client.receive(1, &gip::packet(0x0b, SYSTEM | 4, 2, &[1]), &tx, &mut test)?;
        client.tick(1, &tx, &mut test, &bonds)?;
        assert!(writes.borrow().is_empty());
        client.endpoints.get_mut(&0).unwrap().start_request = None;
        client.tick(1, &tx, &mut test, &bonds)?;
        assert_eq!(writes.take(), [vec![5, SYSTEM, 1, 1, 3]]);
        let now = Instant::now();
        client.next_full_power = Some(now);
        client.receive(1, &gip::packet(0x20, 3, 2, &[16; 14]), &tx, &mut test)?;
        client.tick(1, &tx, &mut test, &bonds)?;
        assert_eq!(writes.take(), [vec![5, SYSTEM, 2, 1, 3]]);
        Ok(())
    }

    #[test]
    fn keep_awake_follows_the_pairing_and_leaves_playback_running() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-awake-{}", crate::hex(&salt)));
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let now = Instant::now();
            let mut s = Session::new(radio, false, now, Bonds::load(&dir, ap)?);
            let bond = Bonds::fixture([[2; 6]]).credential([2; 6]).unwrap();
            let playing = |mac| -> io::Result<Client> {
                let mut client = Client::new(mac, Link::Encrypted);
                client.endpoints.entry(0).or_default().protected = true;
                let ep = client.endpoints.entry(1).or_default();
                ep.protected = true;
                let at = Instant::now();
                let mut audio = crate::audio::Audio::new(&[0, 5], (0, 0), at).unwrap();
                audio.tick(at)?;
                audio.control(&[2, 0, 5], at);
                audio.control(&[3, 0, 50, 50, 100, 0, 0, 0], at);
                let (read, mut speaker) = crate::audio::audio_pipe()?;
                speaker.write_all(&[1; 512])?;
                audio.attach_test_pipes(None, Some(read), at);
                ep.audio = Some(audio);
                Ok(client)
            };
            for (slot, mac) in [(1, [2; 6]), (2, [4; 6])] {
                s.bonds.invite(mac, now);
                assert!(s.bonds.authorize(mac, bond, now)?);
                s.clients.0.insert(slot, playing(mac)?);
            }
            for invalid in [
                "keep-awake 3 off",
                "keep-awake 1 yes",
                "keep-awake 060606060606 off",
            ] {
                assert!(command(&mut s, invalid)?.starts_with("ERR "));
            }
            s.read_only = true;
            assert!(command(&mut s, "keep-awake 1 off")?.contains("read-only"));
            s.read_only = false;
            assert!(command(&mut s, "keep-awake 1 off")?.starts_with("OK "));
            let paired = s.controllers(now).paired.unwrap();
            assert_eq!(paired[0].accessory_keep_awake, Some(false));
            assert_eq!(paired[1].accessory_keep_awake, Some(true));
            assert!(command(&mut s, "paired")?.contains("Keep awake during accessory use (off)"));
            writes.try_iter().for_each(drop);
            s.tick()?;
            // Both controllers receive their audio. Only the second gets
            // the primary endpoint's idle timer refresh.
            let sent: Vec<_> = writes.try_iter().collect();
            assert_eq!(sent.len(), 3);
            assert_eq!((sent[0][60], sent[1][60]), (0x60, 0x60));
            assert_eq!(&sent[2][36..42], &[4; 6]);
            assert_eq!(&sent[2][60..65], &[5, SYSTEM, 1, 1, 3]);

            // Simulate a restart, a slot change and a change made offline.
            s.clients.0.clear();
            s.bonds = Bonds::load(&dir, ap)?;
            assert!(command(&mut s, "keep-awake 040404040404 off")?.starts_with("OK "));
            s.clients.0.insert(3, playing([2; 6])?);
            s.clients.0.insert(1, playing([4; 6])?);
            assert!(
                s.snapshot(now)
                    .devices
                    .iter()
                    .all(|d| d.accessory_keep_awake == Some(false))
            );
            s.tick()?;
            assert_eq!(
                writes.try_iter().map(|p| p[60]).collect::<Vec<_>>(),
                [0x60, 0x60]
            );
            assert!(command(&mut s, "keep-awake 3 on")?.starts_with("OK "));
            let saved = Bonds::load(&dir, ap)?;
            assert!(saved.keep_awake_enabled([2; 6]));
            assert!(!saved.keep_awake_enabled([4; 6]));
            assert!(saved.rumble_enabled([2; 6]));
            // Re-enabling ignores the previous period and takes effect on
            // the next one without having to reconnect or restart audio.
            let client = s.clients.0.get_mut(&3).unwrap();
            let route = Route {
                transmit: &|data, delivery| s.r.submit_gip(3, [2; 6], true, data, delivery),
                id: 3,
                index: 0,
            };
            let at = Instant::now() + crate::audio::INTERVAL;
            client.refresh_power(&route, &s.bonds, at)?;
            assert!(writes.try_recv().is_err());
            let ep = client.endpoints.get_mut(&1).unwrap();
            assert!(matches!(
                ep.audio.as_mut().unwrap().tick(at)?,
                Some(crate::audio::Action::Render(_))
            ));
            client.refresh_power(&route, &s.bonds, at)?;
            assert_eq!(&writes.try_recv().unwrap()[60..65], &[5, SYSTEM, 1, 1, 3]);
            Ok(())
        })?;
        std::fs::remove_dir_all(dir)
    }

    #[test]
    fn power_off_requests_one_ready_gamepad_and_keeps_its_pairing() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let now = Instant::now();
            let bonds = Bonds::fixture([[2; 6], [4; 6], [6; 6], [8; 6], [10; 6]]);
            let mut s = Session::new(radio, false, now, bonds);
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            for id in 1..=5 {
                let mut client = Client::new([2 * id; 6], Link::Encrypted);
                let ep = client.endpoints.entry(0).or_default();
                let mut pad = Pad::recording(profile);
                ep.input_seen = id != 3;
                if id == 4 {
                    pad.profile.layout = metadata::Layout::Headset;
                }
                ep.pad = Some(pad);
                if id == 5 {
                    client.link = Link::open(now);
                }
                s.clients.0.insert(id, client);
            }
            writes.try_iter().for_each(drop);
            for invalid in ["3", "4", "5", "6", "2 extra"] {
                assert!(command(&mut s, &format!("power-off {invalid}"))?.starts_with("ERR "));
            }
            assert!(writes.try_recv().is_err());
            s.read_only = true;
            assert!(command(&mut s, "power-off 040404040404")?.starts_with("OK Slot 2"));
            let sent = writes.try_recv().unwrap();
            assert_eq!(&sent[32..34], &[0x88, 0x42]);
            assert_eq!(&sent[36..42], &[4; 6]);
            assert_eq!(&sent[60..65], &gip::packet(5, SYSTEM, 1, &[4]));
            assert!(s.clients.0[&1].input_ready() && s.clients.0[&2].input_ready());
            assert!(s.clients.0[&1].next_full_power.is_some());
            assert!(s.clients.0[&2].next_full_power.is_none());
            assert!(s.bonds.paired().contains_key(&[4; 6]));
            // A stale menu click must never power down a replacement in the same slot.
            let replacement = s.clients.0.remove(&1).unwrap();
            s.clients.0.insert(2, replacement);
            assert!(command(&mut s, "power-off 040404040404")?.starts_with("ERR "));
            assert!(writes.try_recv().is_err());
            Ok(())
        })
    }

    #[test]
    fn controller_checks_target_one_encrypted_gamepad_and_restore_outputs() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let now = Instant::now();
            let mut s = Session::new(radio, false, now, Bonds::fixture([[2; 6], [4; 6], [6; 6]]));
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            for id in [1, 2] {
                let mut client = Client::new([2 * id; 6], Link::Encrypted);
                client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
                s.clients.0.insert(id, client);
            }
            writes.try_iter().for_each(drop);
            for invalid in ["identify 3", "identify 060606060606", "test-rumble 2 extra"] {
                assert!(command(&mut s, invalid)?.starts_with("ERR "));
            }
            assert!(command(&mut s, "identify 040404040404")?.starts_with("OK Slot 2"));
            let pads = s.controllers(now).controllers;
            assert!(!pads[0].checking && pads[1].checking);
            assert!(command(&mut s, "power-off 2")?.contains("already in progress"));
            assert!(command(&mut s, "test-rumble 2")?.starts_with("ERR "));
            assert!(s.clients.0[&1].endpoints[&0].check.is_none());
            let sent: Vec<_> = writes.try_iter().collect();
            assert_eq!(sent.len(), 2);
            for p in &sent {
                assert_eq!(&p[32..34], &[0x88, 0x42]);
                assert_eq!(&p[36..42], &[4; 6]);
            }
            assert_eq!(&sent[0][60..67], &gip::packet(10, SYSTEM, 1, &[0, 2, 20]));
            assert_eq!(
                &sent[1][60..73],
                &gip::packet(9, 0, 1, &[0, 15, 0, 0, 60, 60, 20, 15, 1])
            );

            let out = std::cell::RefCell::new(Vec::new());
            let route = Route {
                id: 2,
                index: 0,
                transmit: &|data, _| {
                    out.borrow_mut().push(data.to_vec());
                    Ok(())
                },
            };
            let ep = s
                .clients
                .0
                .get_mut(&2)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            let start = Instant::now();
            ep.tick(
                &route,
                &mut s.trigger_test,
                start + Duration::from_secs(1),
                true,
            )?;
            assert!(out.borrow().is_empty());
            ep.tick(
                &route,
                &mut s.trigger_test,
                start + Duration::from_secs(2),
                true,
            )?;
            assert_eq!(out.take(), [gip::packet(9, 0, 2, &stop_rumble())]);
            ep.tick(
                &route,
                &mut s.trigger_test,
                start + Duration::from_secs(3),
                true,
            )?;
            assert!(out.borrow().is_empty());
            ep.tick(
                &route,
                &mut s.trigger_test,
                start + Duration::from_secs(4),
                true,
            )?;
            assert_eq!(out.take(), [gip::packet(10, SYSTEM, 2, &[0, 1, 20])]);
            assert!(ep.check.is_none());

            assert!(command(&mut s, "test-rumble 2")?.starts_with("OK "));
            let first = writes.try_recv().unwrap();
            assert_eq!(
                &first[60..73],
                &gip::packet(9, 0, 3, &[0, 15, 0, 0, 70, 0, 40, 0, 0])
            );
            let ep = s
                .clients
                .0
                .get_mut(&2)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            let start = Instant::now();
            for step in 1..=4 {
                ep.tick(
                    &route,
                    &mut s.trigger_test,
                    start + Duration::from_millis(550 * step),
                    true,
                )?;
            }
            assert_eq!(
                out.take(),
                [
                    gip::packet(9, 0, 4, &[0, 15, 0, 0, 0, 70, 40, 0, 0]),
                    gip::packet(9, 0, 5, &[0, 15, 65, 0, 0, 0, 40, 0, 0]),
                    gip::packet(9, 0, 6, &[0, 15, 0, 65, 0, 0, 40, 0, 0]),
                    gip::packet(9, 0, 7, &stop_rumble()),
                ]
            );
            assert!(ep.check.is_none());
            Ok(())
        })
    }

    #[test]
    fn controller_checks_respect_mute_and_capabilities() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            let mut client = Client::new([2; 6], Link::Encrypted);
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
            s.clients.0.insert(1, client);
            writes.try_iter().for_each(drop);
            assert!(command(&mut s, "test-rumble 1")?.starts_with("OK "));
            s.bonds.global_rumble = false;
            s.tick()?;
            let sent: Vec<_> = writes.try_iter().collect();
            assert_eq!(sent.len(), 2);
            assert_eq!(&sent[1][60..73], &gip::packet(9, 0, 2, &stop_rumble()));
            assert!(command(&mut s, "test-rumble 1")?.contains("disabled"));
            assert!(command(&mut s, "identify 1")?.contains("light only"));
            let flash = writes.try_recv().unwrap();
            assert_eq!(&flash[60..67], &gip::packet(10, SYSTEM, 1, &[0, 2, 20]));
            s.tick()?;
            assert!(writes.try_recv().is_err());
            let client = s.clients.0.get_mut(&1).unwrap();
            client.endpoints.clear();
            let mut pad = Pad::recording(profile);
            pad.profile.rumble = false;
            client.endpoints.entry(0).or_default().pad = Some(pad);
            assert!(command(&mut s, "test-rumble 1")?.contains("does not support"));
            assert!(command(&mut s, "identify 1")?.contains("light only"));
            s.tick()?;
            assert_eq!(writes.try_recv().unwrap()[60], 10);
            assert!(writes.try_recv().is_err());
            let client = s.clients.0.get_mut(&1).unwrap();
            client.endpoints.clear();
            let mut pad = Pad::recording(profile);
            pad.profile.led = false;
            client.endpoints.entry(0).or_default().pad = Some(pad);
            assert!(command(&mut s, "identify 1")?.starts_with("ERR "));
            s.bonds.global_rumble = true;
            assert!(command(&mut s, "identify 1")?.contains("grips only"));
            assert_eq!(writes.try_recv().unwrap()[60], 9);
            assert!(writes.try_recv().is_err());
            Ok(())
        })
    }

    #[test]
    fn rumble_follows_saved_devices_and_stops_live_playback() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-rumble-{}", crate::hex(&salt)));
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let now = Instant::now();
            let mut s = Session::new(radio, true, now, Bonds::load(&dir, ap)?);
            let bond = Bonds::fixture([[2; 6]]).credential([2; 6]).unwrap();
            for mac in [[2; 6], [4; 6]] {
                s.bonds.invite(mac, now);
                assert!(s.bonds.authorize(mac, bond, now)?);
            }
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            let mut client = Client::new([2; 6], Link::Encrypted);
            client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
            s.clients.0.insert(1, client);
            let mut report = [0; 14];
            report[0] = 0x10;
            s.trigger_test.select(1, "Pad", &report, false, now);
            assert!(s.trigger_test.owns(1));
            writes.try_iter().for_each(drop);
            for invalid in ["rumble 2 off", "rumble 1 yes", "rumble 060606060606 on"] {
                assert!(command(&mut s, invalid)?.starts_with("ERR "));
            }
            assert!(command(&mut s, "rumble 1 off")?.starts_with("OK "));
            s.tick()?;
            let stop = gip::packet(9, 0, 1, &stop_rumble());
            assert!(
                writes
                    .try_iter()
                    .any(|p| p.get(60..60 + stop.len()) == Some(stop.as_slice()))
            );
            assert!(!s.trigger_test.owns(1));
            assert!(s.bonds.rumble_enabled([4; 6]));
            assert!(command(&mut s, "rumble 040404040404 off")?.starts_with("OK "));
            let client = s.clients.0.remove(&1).unwrap();
            s.clients.0.insert(3, client);
            s.bonds = Bonds::load(&dir, ap)?;
            assert!(!s.snapshot(now).devices[0].rumble_enabled);
            assert_eq!(command(&mut s, "rumble off")?, "OK Global rumble off.");
            assert!(command(&mut s, "rumble 3 on")?.starts_with("OK "));
            assert!(!s.bonds.rumble_enabled([2; 6]));
            assert!(!Bonds::load(&dir, ap)?.global_rumble);
            assert_eq!(command(&mut s, "rumble on")?, "OK Global rumble on.");
            assert!(s.bonds.rumble_enabled([2; 6]));
            assert!(!s.bonds.rumble_enabled([4; 6]));
            Ok(())
        })?;
        std::fs::remove_dir_all(dir)
    }

    #[test]
    fn nicknames_follow_saved_devices_across_slots_and_restart() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-names-{}", crate::hex(&salt)));
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let ap = radio.mac;
            let now = Instant::now();
            let mut s = Session::new(radio, false, now, Bonds::load(&dir, ap)?);
            let bond = Bond {
                issuer: crate::trust::Issuer::Microsoft,
                version: 2,
                vendor: 0x045e,
                product: 0x02ea,
                fingerprint: [7; 32],
            };
            for mac in [[2; 6], [4; 6]] {
                s.bonds.invite(mac, now);
                assert!(s.bonds.authorize(mac, bond, now)?);
            }
            s.clients.0.insert(1, Client::new([2; 6], Link::Encrypted));
            writes.try_iter().for_each(drop);
            assert!(command(&mut s, "rename 1 Living Room")?.starts_with("OK "));
            assert!(command(&mut s, "rename 040404040404 José")?.starts_with("OK "));
            for invalid in [
                "rename 2 Name",
                "rename 1 ",
                "rename 1 bad\nname",
                "rename 1 \x1b[31m",
                "rename 060606060606 Name",
            ] {
                assert!(command(&mut s, invalid)?.starts_with("ERR "));
            }
            assert!(command(&mut s, &format!("rename 1 {}", "a".repeat(65)))?.starts_with("ERR "));
            assert!(writes.try_recv().is_err());
            let list = command(&mut s, "paired")?;
            assert!(list.contains("offline   José - Xbox One S Wireless Controller"));
            assert!(list.contains("Living Room - Xbox One S Wireless Controller"));
            let tray = s.controllers(now).paired.unwrap();
            assert_eq!(tray[1].nickname.as_deref(), Some("José"));
            assert_eq!(tray[1].id, [4; 6]);
            assert!(matches!(tray[1].state, PairedState::Offline));
            s.bonds = Bonds::load(&dir, ap)?;
            assert!(s.bonds.authorize([2; 6], bond, now)?);
            // Reconnect the first gamepad under its saved name. A live
            // rename must not replace its input handle until it reconnects.
            let packet = controller_packets(ap);
            let connect = |s: &mut Session<Radio>, rename: bool| -> io::Result<()> {
                s.event(&packet(0, &[]))?;
                s.event(&packet(0x88, &hello(0, 0x045e, 0x02ea, [1, 0, 0, 0])))?;
                let client = s.clients.0.get_mut(&1).unwrap();
                client.link = Link::key_installed(3, Instant::now());
                client.endpoints.get_mut(&0).unwrap().record_input = true;
                s.event(&packet(0x70, &wire::ENCRYPT_CONFIRM))?;
                if rename {
                    assert!(command(s, "rename 020202020202 Blue")?.starts_with("OK "));
                }
                s.event(&packet(
                    0x4188,
                    &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE),
                ))
            };
            s.link_lost(1, "test")?;
            connect(&mut s, false)?;
            s.event(&packet(0x4188, &gip::packet(0x20, 0, 1, &[0; 14])))?;
            assert!(command(&mut s, "rename 1 Green")?.starts_with("OK "));
            let ep = &s.clients.0[&1].endpoints[&0];
            assert_eq!(ep.input_nickname.as_deref(), Some("Living Room"));
            assert!(ep.pad.is_some());
            s.link_lost(1, "test")?;
            connect(&mut s, true)?;
            let ep = s
                .clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            assert_eq!(ep.input_nickname.as_deref(), Some("Blue"));
            assert!(ep.pad.as_mut().unwrap().take_events().is_empty());
            s.clients.0.insert(1, Client::new([4; 6], Link::Encrypted));
            s.clients.0.insert(2, Client::new([2; 6], Link::open(now)));
            let view = s.snapshot(now);
            assert_eq!(view.devices[0].nickname.as_deref(), Some("José"));
            assert!(view.devices[1].nickname.is_none());
            s.clients.0.get_mut(&2).unwrap().link = Link::Encrypted;
            let view = s.snapshot(now);
            assert_eq!(view.devices[1].nickname.as_deref(), Some("Blue"));
            assert!(command(&mut s, "rename 2 --clear")?.starts_with("OK "));
            assert!(command(&mut s, "unpair 1")?.starts_with("OK "));
            let saved = Bonds::load(&dir, ap)?;
            assert!(saved.paired()[&[2; 6]].nickname.is_none());
            assert!(!saved.paired().contains_key(&[4; 6]));
            Ok(())
        })?;
        std::fs::remove_dir_all(dir)
    }

    #[test]
    fn status_isolates_activity_and_signal_across_slots_and_reconnects() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, _| {
            let ap = radio.mac;
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
            let packet = |slot, button, dbm: i8| {
                let mut input = [0; 14];
                input[0] = button;
                let mut raw = wire::tests::incoming(
                    slot,
                    [slot * 2; 6],
                    0x4188,
                    &gip::packet(0x20, 0, 1, &input),
                    true,
                );
                raw[40..46].copy_from_slice(&ap);
                raw[5] |= 0x20;
                raw[6] |= 1;
                raw[16] = dbm as u8;
                raw
            };
            for slot in [1, 2] {
                let mut client = Client::new([slot * 2; 6], Link::Encrypted);
                client.endpoints.entry(0).or_default().pad = Some(Pad::recording(profile));
                s.clients.0.insert(slot, client);
            }
            s.event(&packet(1, 0x10, -52))?;
            s.event(&packet(2, 0, -80))?;
            let last = s.clients.0[&1].endpoints[&0]
                .pad
                .as_ref()
                .unwrap()
                .last_activity()
                .unwrap();
            let mut wrong_peer = packet(1, 0x10, -25);
            wrong_peer[8] = 2;
            s.event(&wrong_peer)?;
            let mut unprotected = packet(2, 0x10, -31);
            unprotected[37] &= !0x40;
            s.event(&unprotected)?;
            let mut idle = packet(1, 0, -32);
            idle[5] &= !0x20;
            s.event(&idle)?;
            // A repeated report is still radio traffic, but isn't delivered twice.
            s.event(&idle)?;
            let view = s.snapshot(last + Duration::from_secs(65));
            let a = view.devices[0].wireless.as_ref().unwrap();
            let b = view.devices[1].wireless.as_ref().unwrap();
            assert_eq!((a.packets, a.input_reports), (3, 2));
            assert_eq!((b.packets, b.input_reports), (1, 1));
            assert_eq!(a.signal_history.len(), 1);
            assert!(a.signal_history[0].ms_ago >= 65000);
            assert!(b.report_interval_us.is_none());
            assert_eq!(view.channel, Some(36));
            assert_eq!(view.devices[0].signal_dbm, Some(-52));
            assert_eq!(view.devices[0].endpoint.last_activity_seconds_ago, Some(65));
            assert_eq!(view.devices[1].signal_dbm, Some(-80));
            assert_eq!(view.devices[1].endpoint.last_activity_seconds_ago, None);
            s.event(&packet(2, 0x20, -47))?;
            s.event(&[0, 0, 0xe0, 8, 1, 0, 0, 0, 0])?;
            s.event(&controller_packets(ap)(0, &[]))?;
            let view = s.snapshot(Instant::now());
            assert_eq!(view.devices[0].signal_dbm, None);
            assert_eq!(view.devices[0].endpoint.last_activity_seconds_ago, None);
            assert_eq!(view.devices[1].signal_dbm, Some(-47));
            assert!(view.devices[1].endpoint.last_activity_seconds_ago.is_some());
            Ok(())
        })
    }

    #[test]
    fn original_elite_wireless_session_and_reconnect() -> io::Result<()> {
        use evdev::{KeyCode, KeyEvent};

        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let packet = controller_packets(radio.mac);
            let mut session = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            let announce = hello(0, 0x045e, 0x02e3, [1, 0, 0, 0]);
            // Use the published gamepad descriptor with the Elite input length.
            let mut blob = metadata::SAMPLE;
            blob[16 + 0x77 + 1 + 3] = 29;
            let identify = gip::packet(4, SYSTEM, 2, &blob);
            let status = gip::packet(3, SYSTEM, 3, &[0x87]);
            let confirm = packet(0x70, &wire::ENCRYPT_CONFIRM);
            for _ in 0..2 {
                session.event(&packet(0, &[]))?;
                writes.try_iter().for_each(drop);
                session.event(&packet(0x88, &announce))?;
                session.event(&packet(0x88, &identify))?;
                session.event(&packet(0x88, &status))?;
                let before = session.snapshot(Instant::now());
                assert_eq!(before.connected, 0);
                assert_eq!(
                    before.devices[0].state,
                    crate::status::State::Authenticating
                );
                let client = session.clients.0.get_mut(&1).unwrap();
                let ep = client.endpoints.get_mut(&0).unwrap();
                assert_eq!(ep.name, "Xbox Elite Wireless Controller");
                let battery = before.devices[0].endpoint.battery.as_ref().unwrap();
                assert_eq!((battery.percent, battery.charging), (85, Some(false)));
                assert!(!battery.rechargeable);
                assert!(ep.pad.is_none() && ep.security.is_some());

                // The RSA exchange is exercised separately by synthetic_v1_original_elite.
                ep.security = None;
                ep.tx = None;
                ep.auth_deadline = None;
                ep.record_input = true;
                client.link = Link::key_installed(3, Instant::now());
                session.event(&confirm)?;
                assert!(session.clients.0[&1].endpoints[&0].pad.is_none());
                session.event(&packet(0x4188, &identify))?;
                let sent: Vec<_> = writes.try_iter().collect();
                assert!(
                    sent.iter()
                        .any(|p| p.get(60..67) == Some(&[10, SYSTEM, 3, 3, 0, 1, 20]))
                );
                assert!(!sent.iter().any(|p| p.get(60) == Some(&ENABLE_PADDLES)));
                let stop = gip::packet(9, 0, 1, &stop_rumble());
                assert!(sent.iter().any(|p| p.get(32..34) == Some(&[0x88, 0x42])
                    && p.get(60..60 + stop.len()) == Some(stop.as_slice())));

                let mut data = [0; 29];
                data[28] = 2;
                let main = gip::packet(0x20, 0, 4, &data);
                session.event(&packet(0x88, &main))?; // Unprotected input is ignored.
                session.event(&packet(0x4188, &gip::packet(0x20, 0, 5, &data[..28])))?;
                assert!(!session.clients.0[&1].endpoints[&0].input_seen);
                session.event(&packet(0x4188, &main))?;
                data[0] = 0x10; // A mapped press releases the held grip.
                session.event(&packet(0x4188, &gip::packet(0x20, 0, 6, &data)))?;
                for (seq, down) in [(7, 1), (8, 0)] {
                    session.event(&packet(0x4188, &gip::packet(7, SYSTEM, seq, &[down, 0x5b])))?;
                }
                session.event(&packet(0x4188, &gip::packet(3, SYSTEM, 9, &[0x9a])))?;
                let ep = session
                    .clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                assert!(ep.input_seen);
                let pad = ep.pad.as_mut().unwrap();
                assert!(pad.active(Instant::now()));
                let events = pad.take_events();
                for key in [KeyCode(0x225), KeyCode::BTN_MODE] {
                    let values: Vec<_> = events
                        .iter()
                        .filter(|e| e.event_type() == evdev::EventType::KEY && e.code() == key.0)
                        .map(|e| e.value())
                        .collect();
                    assert_eq!(values, [1, 0]);
                }
                assert!(events.contains(&*KeyEvent::new(KeyCode::BTN_SOUTH, 1)));
                let motors = [0, 15, 10, 20, 30, 40, 50, 0, 0];
                assert_eq!(pad.vibration(&motors), (9, motors.to_vec()));
                let after = session.snapshot(Instant::now());
                assert_eq!(after.connected, 1);
                let d = &after.devices[0];
                assert!(d.encrypted);
                assert!(d.endpoint.capabilities.as_ref().unwrap().paddles);
                assert!(d.endpoint.last_activity_seconds_ago.is_some());
                let battery = d.endpoint.battery.as_ref().unwrap();
                assert_eq!((battery.percent, battery.charging), (50, Some(true)));
                assert!(battery.rechargeable);
                session.event(&[0, 0, 0xe0, 8, 1, 0, 0, 0, 0])?;
                assert!(session.clients.0.is_empty());
                let paused = session.reconnects.0[0].pad.as_mut().unwrap();
                let releases = paused.pad.take_events();
                assert!(releases.iter().all(|e| e.value() == 0));
                assert!(releases.contains(&*KeyEvent::new(KeyCode(0x225), 0)));
            }
            Ok(())
        })
    }

    fn elite_metadata(minor: u16, length: u16) -> Vec<u8> {
        metadata::example(
            "Windows.Xbox.Input.Gamepad",
            &[],
            &[],
            &[(0x20, length, 0x10), (0x0c, 17, 0x10), (0x4d, 64, 0x1a)],
            (5, minor),
            &[],
        )
    }

    #[test]
    fn synthetic_elite_paddle_initialization_and_reconnect() -> io::Result<()> {
        use evdev::{AbsoluteAxisCode, AbsoluteAxisEvent, KeyCode, KeyEvent};

        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let packet = controller_packets(radio.mac);
            let mut session = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            let announce = hello(0, 0x045e, 0x0b00, [5, 23, 0, 0]);
            let identify = gip::packet(4, SYSTEM, 2, &elite_metadata(23, 47));
            let confirm = packet(0x70, &wire::ENCRYPT_CONFIRM);
            let ack = gip::packet(1, SYSTEM, 1, &[0, 0x4d, 0, 2, 0, 0, 0, 0, 0]);
            let requests = || writes.try_iter().filter(|p| p.get(60) == Some(&0x4d));
            writes.try_iter().for_each(drop);
            for _ in 0..2 {
                session.event(&packet(0, &[]))?;
                session.event(&packet(0x88, &announce))?;
                session.event(&packet(0x88, &identify))?;
                assert_eq!(requests().count(), 0);

                // Stand in for key exchange and the Linux event device only.
                let client = session.clients.0.get_mut(&1).unwrap();
                client.link = Link::key_installed(3, Instant::now());
                client.endpoints.get_mut(&0).unwrap().record_input = true;
                session.event(&confirm)?;
                session.event(&confirm)?;
                assert!(session.clients.0[&1].endpoints[&0].pad.is_none());
                session.event(&packet(0x4188, &identify))?;
                let sent: Vec<_> = requests().collect();
                assert_eq!(sent.len(), 1);
                assert_eq!(&sent[0][32..34], &[0x88, 0x42]);
                assert_eq!(&sent[0][60..66], &[0x4d, 0x10, 1, 2, 7, 0]);
                assert!(session.clients.0[&1].endpoints[&0].tx.is_some());
                session.event(&packet(0x4188, &ack))?;
                assert!(session.clients.0[&1].endpoints[&0].tx.is_none());
                assert_eq!(
                    session.clients.0[&1].endpoints[&0].paddle_input,
                    Some(PaddleInput::Acknowledged)
                );

                for slot in [0, 2] {
                    let mut data = [0; 17];
                    data[14] = 1;
                    data[15] = slot;
                    let input = gip::packet(0x0c, 0, slot + 1, &data);
                    session.event(&packet(0x4188, &input))?;
                    let ep = session
                        .clients
                        .0
                        .get_mut(&1)
                        .unwrap()
                        .endpoints
                        .get_mut(&0)
                        .unwrap();
                    let events = ep.pad.as_mut().unwrap().take_events();
                    assert_eq!(events.len(), 5);
                    assert!(events.contains(&*KeyEvent::new(KeyCode(0x225), i32::from(slot == 0))));
                    assert!(events.contains(&*AbsoluteAxisEvent::new(
                        AbsoluteAxisCode(0x21),
                        slot.into()
                    )));
                    assert!(!ep.input_seen);
                    assert!(!session.clients.0[&1].connected());
                    let view = session.snapshot(Instant::now());
                    assert_eq!(view.devices[0].endpoint.profile, Some(slot));
                    assert_eq!(
                        view.devices[0]
                            .endpoint
                            .capabilities
                            .as_ref()
                            .unwrap()
                            .paddle_input,
                        Some(PaddleInput::Observed)
                    );
                }
                session.event(&[0, 0, 0xe0, 8, 1, 0, 0, 0, 0])?;
                assert!(session.clients.0.is_empty());
                let paused = session.reconnects.0[0].pad.as_mut().unwrap();
                let releases = paused.pad.take_events();
                assert!(releases.iter().all(|e| e.value() == 0));
                assert!(releases.contains(&*KeyEvent::new(KeyCode(0x225), 0)));
            }
            Ok(())
        })
    }

    #[test]
    fn synthetic_elite_paddle_timeouts_are_bounded_and_isolated() -> io::Result<()> {
        let profile =
            metadata::profile(&elite_metadata(23, 47), (0x045e, 0x0b00), (5, 23)).unwrap();
        let mut ep = Endpoint::default();
        let mut test = TriggerTest::new(false);
        let attempts = std::cell::Cell::new(0);
        let first_timeout = std::cell::Cell::new(None);
        let route = Route {
            id: 1,
            index: 0,
            transmit: &|bytes, _| {
                assert_eq!(bytes, [0x4d, 0x10, 1, 2, 7, 0]);
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    first_timeout.set(Some(Instant::now()));
                }
                Err(io::ErrorKind::TimedOut.into())
            },
        };
        let announce = hello(0, 0x045e, 0x0b00, [5, 23, 0, 0]);
        let identity = Identity::parse(Frame::decode(&announce).unwrap().0.payload).unwrap();
        ep.record_input = true;
        ep.start_input(&route, identity, profile, &[], None)?;
        assert!(ep.pad.is_some());
        // Measure from the sender's timestamp even if this thread was descheduled.
        let completed = ep.tx.as_ref().unwrap().last_sent();
        assert!(completed >= first_timeout.get().unwrap());
        ep.tick(
            &route,
            &mut test,
            completed + Duration::from_millis(99),
            true,
        )?;
        assert_eq!(attempts.get(), 1);
        ep.tick(
            &route,
            &mut test,
            completed + Duration::from_millis(100),
            true,
        )?;
        assert_eq!(attempts.get(), 2);

        // A zero-byte acknowledgement requests another send without progress.
        let repeat = gip::packet(1, SYSTEM, 1, &[0, 0x4d, 0, 0, 0, 0, 0, 0, 0]);
        ep.receive(
            &route,
            Frame::decode(&repeat).unwrap().0,
            None,
            false,
            &mut test,
            &mut diagnostics::Reception::default(),
        )?;
        assert_eq!(attempts.get(), 3);
        ep.tick(&route, &mut test, completed + Duration::from_secs(1), true)?;
        assert!(ep.tx.is_none());
        assert_eq!(ep.paddle_input, Some(PaddleInput::Unconfirmed));
        assert_eq!(attempts.get(), 3);
        let main = gip::packet(0x20, 0, 1, &[0; 47]);
        ep.receive(
            &route,
            Frame::decode(&main).unwrap().0,
            None,
            false,
            &mut test,
            &mut diagnostics::Reception::default(),
        )?;
        assert!(ep.input_seen);
        assert_eq!(ep.paddle_input, Some(PaddleInput::Unconfirmed));
        for len in [16, 17] {
            let split = gip::packet(0x0c, 0, 2, &vec![0; len]);
            ep.receive(
                &route,
                Frame::decode(&split).unwrap().0,
                None,
                false,
                &mut test,
                &mut diagnostics::Reception::default(),
            )?;
            assert_eq!(ep.paddle_input == Some(PaddleInput::Observed), len == 17);
        }

        let disconnected = Route {
            transmit: &|_, _| Err(io::Error::from_raw_os_error(nix::libc::ENODEV)),
            ..route
        };
        assert!(crate::usb::disconnected(
            &ep.enable_paddles(&disconnected, profile).unwrap_err()
        ));
        let timeout = Route {
            transmit: &|_, _| Err(io::ErrorKind::TimedOut.into()),
            ..route
        };
        assert_eq!(
            ep.send_security(&timeout, vec![1]).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires writable /dev/uinput and evdev event access"]
    fn linux_elite_series_2_split_input() -> io::Result<()> {
        use evdev::EventType;

        // Normal discovery supplies the nonempty model name required by uinput.
        let mut peer = Client::new([2; 6], Link::Encrypted);
        let mut test = TriggerTest::new(false);
        let tx = |_: &[u8], _| Ok(());
        let announce = hello(0, 0x045e, 0x0b00, [5, 23, 0, 0]);
        peer.receive(1, &announce, &tx, &mut test)?;
        let identify = gip::packet(4, SYSTEM, 2, &elite_metadata(23, 47));
        peer.endpoints.get_mut(&0).unwrap().input_nickname = Some("Blue Pad".into());
        peer.receive(1, &identify, &tx, &mut test)?;
        let ep = peer.endpoints.get_mut(&0).unwrap();
        assert!(!ep.name.is_empty());
        let pad = ep
            .pad
            .as_mut()
            .ok_or_else(|| io::Error::other("could not create Elite Series 2 uinput device"))?;
        let mut dev = crate::gamepad::tests::reader(pad)?;
        let path = pad
            .event_path
            .as_deref()
            .expect("missing gamepad event path");
        let expected = "[1] Blue Pad - Xbox Elite Wireless Controller Series 2";
        assert_eq!(evdev::Device::open(path)?.name(), Some(expected));
        assert_eq!(dev.name(), Some(expected));
        assert_eq!(dev.input_id().product(), 0x0b00);
        let axis = dev.get_abs_state()?[0x21];
        assert_eq!((axis.minimum, axis.maximum), (0, 3));
        for slot in [0, 2] {
            let mut payload = [0; 17];
            payload[14] = 15;
            payload[15] = slot;
            let packet = gip::packet(0x0c, 0, slot + 1, &payload);
            peer.receive(1, &packet, &tx, &mut test)?;
            let events: Vec<_> = dev
                .fetch_events()?
                .map(|e| (e.event_type(), e.code(), e.value()))
                .collect();
            for code in 0x224..=0x227 {
                assert!(events.contains(&(EventType::KEY, code, i32::from(slot == 0))));
            }
            if slot != 0 {
                assert!(events.contains(&(EventType::ABSOLUTE, 0x21, slot.into())));
            }
            assert!(!peer.endpoints[&0].input_seen);
        }
        Ok(())
    }

    fn metadata_fragments(index: u8) -> Vec<u8> {
        let mut chunks = vec![4, 0xf0 | index, 23, 58, 0xb6, 1];
        chunks.extend(&metadata::SAMPLE[..58]);
        chunks.extend([4, 0xa0 | index, 23, 0xba, 0, 58]);
        chunks.extend(&metadata::SAMPLE[58..116]);
        chunks.extend([4, 0xa0 | index, 23, 0xba, 0, 116]);
        chunks.extend(&metadata::SAMPLE[116..174]);
        chunks.extend([4, 0xb0 | index, 23, 8, 0xae, 1]);
        chunks.extend(&metadata::SAMPLE[174..]);
        chunks
    }

    #[test]
    #[ignore = "requires writable /dev/uinput"]
    fn linux_gip_metadata_session() -> io::Result<()> {
        let mut peer = Client::new([2; 6], Link::Encrypted);
        let writes = std::cell::RefCell::new(Vec::new());
        let tx = |data: &[u8], _| {
            writes.borrow_mut().push(data.to_vec());
            Ok(())
        };
        let mut test = TriggerTest::new(false);
        let index = 2;
        let hello = hello(index, 0x045e, 0x0b12, [1, 0, 42, 3]);
        peer.receive(7, &hello, &tx, &mut test)?;
        peer.receive(7, &metadata_fragments(index), &tx, &mut test)?;
        assert!(peer.endpoints[&index].pad.is_none());
        peer.receive(7, &[4, 0xa2, 23, 0, 0xb6, 1], &tx, &mut test)?;
        assert_eq!(writes.borrow()[0], [4, 0x22, 1, 0]);
        assert_eq!(
            writes.borrow()[1],
            [1, 0x22, 23, 9, 0, 4, 0x22, 58, 0, 0, 0, 124, 0]
        );
        assert_eq!(
            writes.borrow()[2],
            [1, 0x22, 23, 9, 0, 4, 0x22, 182, 0, 0, 0, 0, 0]
        );
        assert_eq!(writes.borrow()[3], [5, 0x22, 2, 1, 0]);
        assert_eq!(writes.borrow()[4], [10, 0x22, 3, 3, 0, 1, 20]);
        assert_eq!(writes.borrow()[5], gip::packet(9, 2, 1, &stop_rumble()));
        peer.receive(
            7,
            &gip::packet(0x20, index, 44, &[0x10; 14]),
            &tx,
            &mut test,
        )?;
        assert!(peer.endpoints[&index].input_seen);
        assert_eq!(
            peer.endpoints[&index].name,
            "Xbox Wireless Controller (Series X|S)"
        );
        assert!(!peer.endpoints.contains_key(&0));
        peer.receive(7, &[3, SYSTEM | index, 24, 4, 0, 0, 0, 0], &tx, &mut test)?;
        assert!(peer.endpoints[&index].pad.is_none());
        Ok(())
    }

    #[test]
    fn class_configuration_controls_pair_completion_and_timeout_recovery() -> io::Result<()> {
        crate::radio::synthetic_slim::with_original_radio(|radio, writes| {
            let pkt = controller_packets(radio.mac);
            let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([[2; 6]]));
            let blob = metadata::class_example(
                "Microsoft.Xbox.Input.Wheel",
                &[],
                &[],
                &[(32, 17, 16), (33, 11, 16), (10, 3, 8)],
            );
            let begin = |s: &mut Session<Radio>, index| -> io::Result<()> {
                s.event(&pkt(0x4188, &hello(index, 0xfade, 0x24, [1, 0, 4, 2])))?;
                s.clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&index)
                    .unwrap()
                    .record_input = true;
                s.event(&pkt(0x4188, &gip::packet(4, SYSTEM | index, 2, &blob)))
            };
            let expire = |s: &mut Session<Radio>, index| -> io::Result<()> {
                s.clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&index)
                    .unwrap()
                    .config
                    .as_mut()
                    .unwrap()
                    .1 = expired_request();
                s.tick()
            };
            command(&mut s, "pair")?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            s.clients.0.insert(1, Client::new([2; 6], Link::Encrypted));
            begin(&mut s, 0)?;
            s.event(&pkt(0x4188, &gip::packet(33, 0, 3, &[0; 11])))?;
            assert!(!s.clients.0[&1].connected());
            assert_eq!(s.pair.feedback, Some(PairingFeedback::Verifying));
            let config = [12, 8, 8, 0, 0, 0, 0, 0, 0, 0, 2];
            writes.try_iter().for_each(drop);
            s.event(&pkt(0x4188, &gip::packet(33, 0, 4, &config)))?;
            let stop = gip::packet(10, 0, 2, &[3, 0, 0]);
            assert!(
                writes
                    .try_iter()
                    .any(|p| p.get(60..60 + stop.len()) == Some(&stop))
            );
            assert!(s.clients.0[&1].connected());
            assert!(matches!(
                s.pair.feedback,
                Some(PairingFeedback::Paired { slot: 1, .. })
            ));

            begin(&mut s, 2)?;
            expire(&mut s, 2)?;
            assert!(s.last_disconnect.is_none());
            assert!(s.clients.0[&1].endpoints[&0].pad.is_some());
            begin(&mut s, 2)?;
            s.event(&pkt(0x4188, &gip::packet(33, 2, 4, &config)))?;
            assert!(s.clients.0[&1].endpoints[&2].pad.is_some());

            s.clients.0.insert(1, Client::new([2; 6], Link::Encrypted));
            s.clients.0.insert(2, Client::new([4; 6], Link::Encrypted));
            begin(&mut s, 0)?;
            let label = s.clients.0[&1].label(1);
            expire(&mut s, 0)?;
            assert_eq!(
                s.last_disconnect,
                Some(format!(
                    "{label}: disconnected (class configuration timed out)"
                ))
            );
            assert!(!s.clients.0.contains_key(&1));
            assert!(s.clients.0[&2].connected());
            Ok(())
        })
    }

    #[test]
    #[ignore = "requires writable /dev/uinput"]
    fn linux_class_configuration_and_input() -> io::Result<()> {
        for (layout, name, config_cmd, config_request, config, input_len) in [
            (
                metadata::Layout::Wheel,
                "Microsoft.Xbox.Input.Wheel",
                10,
                &[0, 0, 0][..],
                &[12, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0][..],
                17,
            ),
            (
                metadata::Layout::Flight,
                "Microsoft.Xbox.Input.FlightStick",
                0,
                &[][..],
                &[6, 4, 2, 9][..],
                43,
            ),
            (
                metadata::Layout::Arcade,
                "Microsoft.Xbox.Input.ArcadeStick",
                10,
                &[0x21][..],
                &[16, 0, 0, 8][..],
                22,
            ),
        ] {
            let index = 2;
            let mut peer = Client::new([2; 6], Link::Encrypted);
            let writes = std::cell::RefCell::new(Vec::new());
            let tx = |data: &[u8], _| {
                writes.borrow_mut().push(data.to_vec());
                Ok(())
            };
            let mut test = TriggerTest::new(false);
            peer.receive(1, &hello(index, 0xfade, 0x24, [1, 0, 4, 2]), &tx, &mut test)?;
            let mut messages = vec![(32, input_len, 16)];
            let (_, _, response) = layout.configuration().unwrap();
            if layout == metadata::Layout::Flight {
                messages.extend([(0, 4, 0x20), (1, 6, 0x20), (2, 34, 8)]);
            } else {
                messages.extend([(config_cmd, 3, 8), (response, config.len() as u16, 16)]);
            }
            let blob = metadata::class_example(name, &[], &[], &messages);
            peer.receive(1, &gip::packet(4, SYSTEM | index, 2, &blob), &tx, &mut test)?;
            assert!(peer.endpoints[&index].pad.is_none());
            assert!(
                writes
                    .borrow()
                    .contains(&gip::packet(config_cmd, index, 1, config_request))
            );
            peer.receive(1, &gip::packet(response, index, 3, config), &tx, &mut test)?;
            assert!(peer.endpoints[&index].pad.is_some());
            if layout == metadata::Layout::Flight {
                assert_eq!(
                    Frame::decode(writes.borrow().last().unwrap())
                        .unwrap()
                        .0
                        .payload,
                    &[0]
                );
                peer.receive(
                    1,
                    &gip::packet(1, index, 4, &[1, 1, 255, 0, 0, 12]),
                    &tx,
                    &mut test,
                )?;
                let last = writes.borrow().last().unwrap().clone();
                let (frame, _) = Frame::decode(&last).unwrap();
                assert_eq!(
                    (frame.command, frame.flags, frame.payload),
                    (1, index, &[1][..])
                );
                peer.receive(
                    1,
                    &gip::packet(1, index, 5, &[2, 3, 16, 20, 30, 0]),
                    &tx,
                    &mut test,
                )?;
                let route = Route {
                    id: 1,
                    index,
                    transmit: &tx,
                };
                let ep = peer.endpoints.get_mut(&index).unwrap();
                exercise_control(ep, &route, &mut test, "led 9 0 12 0 0 1 16 20 30")?;
                let last = writes.borrow().last().unwrap().clone();
                let (frame, _) = Frame::decode(&last).unwrap();
                assert_eq!(
                    (frame.command, frame.flags, frame.payload.len()),
                    (2, index, 34)
                );
                assert_eq!(&frame.payload[..10], &[9, 2, 0, 12, 0, 0, 1, 16, 20, 30]);
            }
            peer.receive(
                1,
                &gip::packet(32, index, 4, &vec![0; input_len as usize]),
                &tx,
                &mut test,
            )?;
            assert!(peer.endpoints[&index].input_seen);
        }
        Ok(())
    }

    #[test]
    fn primary_headset_with_no_usable_pcm_still_starts_and_authenticates() -> io::Result<()> {
        let mut client = Client::new([2; 6], Link::open(Instant::now()));
        let mut test = TriggerTest::new(false);
        let writes = std::cell::RefCell::new(Vec::new());
        let written = std::cell::Cell::new(Instant::now());
        let tx = |bytes: &[u8], _| {
            writes.borrow_mut().push(bytes.to_vec());
            written.set(Instant::now());
            Ok(())
        };
        client.receive(1, &hello(0, 0x045e, 0x0111, [1, 0, 0, 0]), &tx, &mut test)?;
        let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[16, 16], &[]);
        client.receive(1, &gip::packet(4, SYSTEM, 2, &desc), &tx, &mut test)?;
        assert!(client.endpoints[&0].audio.is_none());
        assert!(writes.borrow().iter().any(|p| p[0] == 5 && p[4..] == [0]));
        client.receive(1, &gip::packet(3, SYSTEM, 3, &[0x80]), &tx, &mut test)?;
        let ep = &client.endpoints[&0];
        assert!(ep.security.is_some());
        assert!(ep.tx.as_ref().unwrap().last_sent() >= written.get());
        Ok(())
    }

    #[test]
    fn synthetic_headset_duplex_audio() -> io::Result<()> {
        use std::{cell::RefCell, io::Read};

        let index = 2;
        let flags = SYSTEM | index;
        let mut client = Client::new([6; 6], Link::Encrypted);
        let writes = RefCell::new(Vec::new());
        let tx = |bytes: &[u8], _| {
            writes.borrow_mut().push(bytes.to_vec());
            Ok(())
        };
        let route = Route {
            id: 6,
            index,
            transmit: &tx,
        };
        let mut test = TriggerTest::new(false);
        client.receive(
            6,
            &hello(index, 0x045e, 0x0b17, [1, 0, 0, 0]),
            &tx,
            &mut test,
        )?;
        // Exercise the optional Guide input without requiring a real uinput device.
        client.endpoints.get_mut(&index).unwrap().record_input = true;
        let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, 16], &[]);
        client.receive(6, &gip::packet(4, flags, 2, &desc), &tx, &mut test)?;
        let now = Instant::now();
        let ep = client.endpoints.get_mut(&index).unwrap();
        ep.tick(&route, &mut test, now, true)?;
        assert!(
            writes
                .borrow()
                .ends_with(&[vec![5, flags, 2, 1, 1], vec![8, flags, 3, 3, 2, 9, 16]])
        );
        client.receive(6, &[8, flags, 3, 3, 2, 9, 16], &tx, &mut test)?;
        assert_eq!(writes.borrow().last().unwrap(), &[5, flags, 4, 1, 0]);

        let (mut microphone, capture) = crate::audio::Microphone::open(now)?;
        let (playback, mut speakers) = crate::audio::audio_pipe()?;
        client
            .endpoints
            .get_mut(&index)
            .unwrap()
            .audio
            .as_mut()
            .unwrap()
            .attach_test_pipes(Some(capture), Some(playback), now);

        // 24 kHz mono capture and 48 kHz stereo playback have independent sizes.
        // Request one extra stereo frame. Only the microphone samples belong in the pipe.
        let mic: Vec<_> = (0..192i16)
            .flat_map(|n| (n * 8 - 768).to_le_bytes())
            .collect();
        let speaker: Vec<_> = (0..385i16)
            .flat_map(|n| [n, -n])
            .flat_map(i16::to_le_bytes)
            .collect();
        let mut packet = vec![0x60, flags, 1, 0x82, 0x83, 0, 4, 6];
        packet.extend(&mic);
        let mut usb = wire::tests::incoming(6, client.mac, 0x4188, &packet, true);
        usb[6] |= 1; // RX descriptor marks the protected payload as decrypted.
        let Some(Event::Gip(slot, mac, true, data, _, _)) = wire::decode(&usb, wire::tests::AP)
        else {
            panic!("missing protected microphone packet")
        };
        assert_eq!((slot, mac), (6, client.mac));
        client.receive(slot, data, &tx, &mut test)?;
        let mut received = [0; 384];
        microphone.read_exact(&mut received)?;
        assert_eq!(&received[..], mic);
        speakers.write_all(&speaker)?;
        let ep = client.endpoints.get_mut(&index).unwrap();
        let now = ep.audio.as_ref().unwrap().render_deadline().unwrap();
        ep.tick(&route, &mut test, now, true)?;
        let rendered = writes.borrow_mut().pop().unwrap();
        assert_eq!(&rendered[..6], &[0x60, flags, 1, 0x84, 0x8c, 0]);
        assert_eq!(&rendered[6..], speaker);
        let count = writes.borrow().len();
        ep.tick(&route, &mut test, now + Duration::from_millis(7), true)?;
        assert_eq!(writes.borrow().len(), count);

        // A short capture packet cannot change the flow request. A split stereo
        // frame spans two pipe reads, and idle output is whole frames of silence.
        client.receive(6, &[0x60, flags, 2, 3, 0xfc, 5, 99], &tx, &mut test)?;
        assert_eq!(
            microphone.read(&mut received).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        speakers.write_all(&[1, 2, 3])?;
        let ep = client.endpoints.get_mut(&index).unwrap();
        ep.tick(&route, &mut test, now + Duration::from_millis(8), true)?;
        let idle = writes.borrow_mut().pop().unwrap();
        assert_eq!(&idle[..6], &[0x60, flags, 2, 0x84, 0x8c, 0]);
        assert_eq!(idle[6..], [0; 1540]);
        speakers.write_all(&[4, 5, 6, 7, 8])?;
        ep.tick(&route, &mut test, now + Duration::from_millis(16), true)?;
        let resumed = writes.borrow_mut().pop().unwrap();
        assert_eq!(&resumed[6..14], &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(resumed[14..].iter().all(|v| *v == 0));

        let mut clients = Clients(BTreeMap::from([(6, client)]));
        let view = clients.devices(&Bonds::fixture([]), now);
        let headset = &view[0].accessories[0];
        assert_eq!(headset.index, index);
        assert!(headset.capabilities.is_none());
        let streams = headset.audio.as_ref().unwrap();
        assert!(streams.playback && streams.microphone);
        let client = clients.0.get_mut(&6).unwrap();
        client.receive(6, &[3, flags, 5, 1, 0], &tx, &mut test)?;
        assert!(client.endpoints[&index].audio.is_none());
        assert!(
            clients.devices(&Bonds::fixture([]), now)[0]
                .accessories
                .is_empty()
        );
        // A process forked by a parallel test can retain the write end until
        // exec closes its CLOEXEC descriptors. Still require EOF after teardown.
        use nix::poll::{PollFd, PollFlags, poll};
        use std::os::fd::AsFd;
        let mut events = [PollFd::new(microphone.as_fd(), PollFlags::POLLIN)];
        assert_eq!(
            poll(&mut events, 1000u16)?,
            1,
            "microphone pipe stayed open"
        );
        assert_eq!(microphone.read(&mut received)?, 0);
        Ok(())
    }

    #[test]
    fn headset_mutes_follow_device_reports_and_reject_replaced_mixers() -> io::Result<()> {
        let now = Instant::now();
        let headset = || crate::audio::Audio::new(&[9, 10], (0x1532, 0x0a25), now);
        let mut ep = Endpoint {
            audio: headset(),
            ..Default::default()
        };
        let route = Route {
            id: 3,
            index: 2,
            transmit: &|packet, _| {
                let (frame, _) = Frame::decode(packet).unwrap();
                assert_eq!(frame.command, 8);
                assert_eq!(frame.flags, SYSTEM | 2);
                assert_eq!(frame.payload[1], 7);
                Ok(())
            },
        };
        let mixer = &mut ep.audio.as_mut().unwrap().mixer;
        assert!(mixer.mutes(now).is_none());
        assert!(mixer.update(&[3, 0x86, 55, 50, 50, 25, 0, 0]));
        let first = mixer.mutes(now).unwrap();
        assert!(!first.microphone && first.speaker && first.writable && !first.pending);
        let request = format!("mixer microphone-mute 1 {}", first.instance);
        ep.accessory_command(&route, &request, now)?;
        let mixer = &mut ep.audio.as_mut().unwrap().mixer;
        let waiting = mixer.mutes(now).unwrap();
        assert!(waiting.pending && !waiting.microphone);
        assert!(mixer.update(&[3, 7, 55, 50, 50, 25, 0, 0]));
        let done = mixer.mutes(now).unwrap();
        assert!(done.microphone && done.speaker && !done.writable && !done.pending);
        ep.audio = headset();
        let mixer = &mut ep.audio.as_mut().unwrap().mixer;
        assert!(mixer.update(&[3, 0x86, 55, 50, 50, 25, 0, 0]));
        assert!(ep.accessory_command(&route, &request, now).is_err());
        ep.accessory_command(&route, "mixer microphone-mute 1", now)?;
        Ok(())
    }

    fn exercise_control(
        ep: &mut Endpoint,
        route: &Route,
        test: &mut TriggerTest,
        request: &str,
    ) -> io::Result<()> {
        let id = route.address();
        let addr = control_socket::accessory(&id)?;
        let request = request.to_owned();
        let client = std::thread::spawn(move || control_socket::command(addr, &request));
        let end = Instant::now() + Duration::from_secs(3);
        while !client.is_finished() && Instant::now() < end {
            ep.tick(route, test, Instant::now(), true)?;
            thread::sleep(Duration::from_millis(2));
        }
        client.join().unwrap()
    }
    #[test]
    #[ignore = "requires Linux accessory socket and a PipeWire server"]
    fn linux_headset_mixer_control() -> io::Result<()> {
        let index = 3;
        let mut client = Client::new([4; 6], Link::Encrypted);
        let writes = std::cell::RefCell::new(Vec::new());
        let tx = |data: &[u8], _| {
            writes.borrow_mut().push(data.to_vec());
            Ok(())
        };
        let mut test = TriggerTest::new(false);
        client.receive(
            4,
            &hello(index, 0x1532, 0x0a25, [1, 0, 5, 6]),
            &tx,
            &mut test,
        )?;
        client.endpoints.get_mut(&index).unwrap().record_input = true;
        let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, 10], &[]);
        client.receive(4, &gip::packet(4, SYSTEM | index, 2, &desc), &tx, &mut test)?;
        let route = Route {
            id: 4,
            index,
            transmit: &tx,
        };
        client
            .endpoints
            .get_mut(&index)
            .unwrap()
            .tick(&route, &mut test, Instant::now(), true)?;
        client.receive(
            4,
            &gip::packet(8, SYSTEM | index, 3, &[2, 9, 10]),
            &tx,
            &mut test,
        )?;
        client.receive(
            4,
            &gip::packet(8, SYSTEM | index, 4, &[3, 132, 168, 178, 228, 130, 0, 0]),
            &tx,
            &mut test,
        )?;
        let ep = client.endpoints.get_mut(&index).unwrap();
        assert_eq!(ep.name, "Razer Kaira Pro");
        exercise_control(ep, &route, &mut test, "mixer speaker 25")?;
        assert!(
            writes.borrow().iter().any(|data| Frame::decode(data)
                .is_some_and(|(f, _)| f.command == 8
                    && f.flags == SYSTEM | index
                    && f.payload == [3, 4, 25, 50, 100, 2, 0, 0]))
        );
        client.receive(
            4,
            &gip::packet(8, SYSTEM | index, 5, &[3, 132, 153, 178, 228, 130, 0, 0]),
            &tx,
            &mut test,
        )?;
        assert!(
            client.endpoints[&index]
                .audio
                .as_ref()
                .unwrap()
                .mixer
                .info()
                .unwrap()
                .contains("speaker=25")
        );
        let ep = client.endpoints.get_mut(&index).unwrap();
        assert!(ep.control.is_some());
        ep.audio_action(&route, Err(io::Error::other("test stream failure")))?;
        assert!(ep.control.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires writable /dev/uhid and access to the resulting event device"]
    fn linux_chatpad_hid_input() -> io::Result<()> {
        use evdev::{Device, EventType, KeyCode};
        let mut peer = Client::new([2; 6], Link::Encrypted);
        let tx = |_: &[u8], _| Ok(());
        let mut test = TriggerTest::new(false);
        let index = 2;
        let id = 0xc7ad;
        let keyboard = [
            0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 7, 0x09, 4, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 1, 0x81,
            2, 0x75, 7, 0x95, 1, 0x81, 1, 0xc0,
        ];
        let navigation = [
            5, 1, 9, 5, 0xa1, 1, 5, 9, 0x19, 1, 0x29, 4, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 4, 0x81,
            2, 0x75, 4, 0x95, 1, 0x81, 1, 5, 1, 9, 0x30, 9, 0x31, 0x15, 0x81, 0x25, 0x7f, 0x75, 8,
            0x95, 2, 0x81, 2, 0xc0,
        ];
        for (keyboard_mode, report) in [(true, &keyboard[..]), (false, &navigation[..])] {
            let mut hid = vec![9, 0x21, 0x11, 1, 0, 1, 0x22, report.len() as u8, 0];
            hid.extend(report);
            let blob = metadata::class_example("Windows.Xbox.Input.Chatpad", &hid, &[], &[]);
            peer.receive(1, &hello(index, 0xface, id, [1, 0, 0, 0]), &tx, &mut test)?;
            peer.receive(1, &gip::packet(4, SYSTEM | index, 2, &blob), &tx, &mut test)?;
            assert!(peer.endpoints[&index].hid.is_some());
            if keyboard_mode {
                // sysfs exposes the kernel's parsed keyboard map without access
                // to a user's keyboard event stream.
                let due = Instant::now() + Duration::from_secs(3);
                loop {
                    let registered =
                        std::fs::read_dir("/sys/class/input")?
                            .flatten()
                            .any(|entry| {
                                let dev = entry.path().join("device");
                                if std::fs::read_to_string(dev.join("name"))
                                    .is_ok_and(|name| name.trim() == "Chatpad (face:c7ad)")
                                    && std::fs::read_to_string(dev.join("id/product"))
                                        .is_ok_and(|p| p.trim() == "c7ad")
                                {
                                    return std::fs::read_to_string(dev.join("capabilities/key"))
                                        .ok()
                                        .and_then(|bits| {
                                            u64::from_str_radix(bits.split_whitespace().last()?, 16)
                                                .ok()
                                        })
                                        .is_some_and(|bits| bits & (1 << KeyCode::KEY_A.0) != 0);
                                }
                                false
                            });
                    if registered {
                        break;
                    }
                    if Instant::now() >= due {
                        return Err(io::Error::other(
                            "kernel did not register chatpad keyboard map",
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                peer.receive(
                    1,
                    &gip::packet(3, SYSTEM | index, 9, &[0; 4]),
                    &tx,
                    &mut test,
                )?;
            }
        }
        let end = Instant::now() + Duration::from_secs(3);
        let mut reader: Device = loop {
            if let Some((_, dev)) = evdev::enumerate().find(|(_, d)| {
                d.input_id().vendor() == 0xface
                    && d.input_id().product() == id
                    && d.name() == Some("Chatpad (face:c7ad)")
                    && d.supported_keys()
                        .is_some_and(|keys| keys.contains(KeyCode::BTN_SOUTH))
            }) {
                break dev;
            }
            if Instant::now() >= end {
                return Err(io::Error::other("chatpad input device did not appear"));
            }
            thread::sleep(Duration::from_millis(20));
        };
        reader.grab()?;
        reader.set_nonblocking(true)?;
        for state in [1, 0] {
            peer.receive(
                1,
                &gip::packet(11, SYSTEM | index, 3 + state, &[state, 0, 0]),
                &tx,
                &mut test,
            )?;
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match reader.fetch_events() {
                    Ok(mut events) => {
                        if events.any(|e| {
                            e.event_type() == EventType::KEY
                                && e.code() == KeyCode::BTN_SOUTH.0
                                && e.value() == i32::from(state)
                        }) {
                            break;
                        }
                    }
                    Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e),
                    _ => {}
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::other("chatpad key transition missing"));
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        Ok(())
    }

    #[test]
    fn metadata_is_required_for_every_controller() -> io::Result<()> {
        let mut test = TriggerTest::new(false);
        for (pid, fw) in [
            (0x02d1, [1, 1, 279, 2]),
            (0x02d1, [1, 1, 279, 3]),
            (0x02dd, [1, 1, 279, 2]),
        ] {
            let writes = std::cell::RefCell::new(Vec::new());
            let tx = |data: &[u8], _| {
                writes.borrow_mut().push(data.to_vec());
                Ok(())
            };
            let route = Route {
                id: 1,
                index: 0,
                transmit: &tx,
            };
            let mut endpoint = Endpoint::default();
            let bytes = hello(0, 0x045e, pid, fw);
            endpoint.receive(
                &route,
                Frame::decode(&bytes).unwrap().0,
                None,
                false,
                &mut test,
                &mut diagnostics::Reception::default(),
            )?;
            let now = Instant::now();
            for attempt in 1..=4 {
                endpoint.tick(
                    &route,
                    &mut test,
                    now + Duration::from_millis(500 * attempt),
                    true,
                )?;
            }
            assert_eq!(writes.borrow().iter().filter(|p| p[0] == 4).count(), 4);
            assert!(endpoint.pad.is_none() && endpoint.identity.is_none());
            assert!(writes.borrow().iter().all(|packet| packet[0] == 4));
        }
        Ok(())
    }

    #[test]
    fn windows_and_leds() {
        let start = Instant::now();
        let mut p = Pairing::new(start);
        let idle = Clients::default();
        let active = Clients(BTreeMap::from([(1, Client::new([2; 6], Link::Encrypted))]));
        assert_eq!(p.led(0), 2);
        assert!(p.start(start));
        assert_eq!(p.led(2), 0);
        assert!(!p.start(start + Duration::from_secs(1)));
        assert_eq!(p.tick(start + Duration::from_secs(15), &idle), Tick::Scan);
        assert_eq!(p.tick(start + Duration::from_secs(16), &idle), Tick::Idle);
        assert_eq!(p.tick(start + Duration::from_secs(19), &active), Tick::Idle);
        assert_eq!(
            p.tick(start + Duration::from_secs(60), &active),
            Tick::Close
        );
        assert_eq!(p.led(1), 1);
        assert_eq!(p.led(0), 2);
    }
    #[test]
    fn client_slots_are_independent() {
        let mut table = Clients::default();
        let reconnects = Reconnects::default();
        for n in 1..=16 {
            let mac = [n; 6];
            assert_eq!(table.slot(mac, &reconnects), Some(n));
            table
                .0
                .insert(n, Client::new(mac, Link::open(Instant::now())));
        }
        assert_eq!(table.slot([8; 6], &reconnects), Some(8));
        assert_eq!(table.slot([42; 6], &reconnects), None);
        assert!(table.matched(3, [4; 6], Instant::now()).is_none());
        table.0.remove(&3);
        assert_eq!(table.slot([42; 6], &reconnects), Some(3));
        assert_eq!(
            table.matched(4, [4; 6], Instant::now()).unwrap().mac,
            [4; 6]
        );
    }
}
