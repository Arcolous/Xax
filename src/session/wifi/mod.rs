//! Optional Linux Wi-Fi transport. No USB emulation, dongle firmware or kernel
//! changes. The session still authorizes every association and authenticates
//! the controller before accepting protected GIP or creating Linux devices.
mod ccmp;
mod frames;
mod interface;
mod netlink;
mod nm;
pub(super) mod polling;
mod saved;
mod socket;
#[cfg(test)]
mod tests;

use super::{Bonds, Event, Mac, Session, Wireless, control_socket, wire};
use crate::{gip::SYSTEM, power, status};
use frames::{Incoming, Kind, Reply};
use interface::{Mode, Plan};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    fs::OpenOptions,
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

const HELP: &str = "Experimental Xbox Wireless over Linux Wi-Fi
Usage: xax wifi probe INTERFACE [--channel N | --share]
       xax wifi test-radio INTERFACE [--channel N | --share]
       xax wifi run INTERFACE [[--channel N] [--pause-nm] | --share] [--pair | --saved]

probe checks capabilities without creating any interfaces.
test-radio briefly starts the temporary interfaces with pairing closed.
run uses an idle radio on channel 36 by default. --share requires a compatible
2.4 or 5 GHz connection. Sharing can interrupt Wi-Fi even after Xax exits.
Keep an independent network connection available during tests.
--pause-nm temporarily releases a disconnected station from NetworkManager
to reduce background scans. Requires NetworkManager 1.58+ and excludes --share.
--pair opens pairing at startup. While running, use
xax pair --wait --port wifi:INTERFACE and xax status --port wifi:INTERFACE.
--saved uses the unplugged adapter's single saved Xax profile, read-only.
Turn the controller on normally. Pairing and adapter controls are disabled.
Ctrl-C stops the session and removes the temporary controller interfaces.";

pub(crate) fn port(value: &str) -> bool {
    value
        .strip_prefix("wifi:")
        .is_some_and(interface::valid_name)
}

pub(crate) fn command(args: &[String]) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, HELP);
    if let [flag] = args
        && matches!(flag.as_str(), "--help" | "-h")
    {
        println!("{HELP}");
        return Ok(());
    }
    let [action, name, flags @ ..] = args else {
        return Err(invalid());
    };
    if !matches!(action.as_str(), "run" | "probe" | "test-radio") || !interface::valid_name(name) {
        return Err(invalid());
    }
    let (flags, option) = match flags {
        [opts @ .., flag] if action == "run" && matches!(flag.as_str(), "--pair" | "--saved") => {
            (opts, Some(flag.as_str()))
        }
        _ => (flags, None),
    };
    let (flags, pause) = match flags {
        [opts @ .., flag] if action == "run" && flag == "--pause-nm" => (opts, true),
        _ => (flags, false),
    };
    let mode = match flags {
        [] => Mode::Dedicated(36),
        [flag] if flag == "--share" && !pause => Mode::Share,
        [flag, n] if flag == "--channel" => Mode::Dedicated(n.parse().map_err(|_| invalid())?),
        _ => return Err(invalid()),
    };
    let mut plan = Plan::inspect(name, mode)?;
    if mode == Mode::Share {
        eprintln!(
            "Experimental sharing can interrupt Wi-Fi even after Xax exits. An MT7922 needed its driver reattached to recover. Keep an independent connection available."
        );
    }
    if action == "probe" {
        println!(
            "Channel {} is a candidate. Simultaneous interface creation, Xbox traffic and latency require a live test.",
            plan.channel
        );
        return Ok(());
    }
    if action == "test-radio" {
        let mac = plan.mac;
        let io = socket::Socket::bind(plan.start()?, mac)?;
        io.beacon(false)?;
        std::thread::sleep(Duration::from_secs(1));
        io.interfaces.check()?;
        drop(io);
        println!(
            "Temporary AP, monitor and beacon update accepted. Pairing and controller traffic still need a live test."
        );
        return Ok(());
    }
    let stop = crate::stop_signals()?;
    if pause {
        signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    }
    let port = format!("wifi:{name}");
    let _reservation = (option == Some("--saved"))
        .then(saved::reserve)
        .transpose()?;
    // In saved mode the adapter control socket must never accept pair,
    // unpair, rename or setting changes for the original USB profile.
    let (bonds, mut control) = if option == Some("--saved") {
        let (address, bonds) = saved::load(&Bonds::state_dir()?, plan.mac)?;
        plan.use_saved(address)?;
        (bonds, None)
    } else {
        let control = control_socket::Server::new(control_socket::adapter(&port)?)?;
        (Bonds::open(plan.mac)?, Some(control))
    };
    let mut status = status::Server::bind(&port)?;
    crate::trust::load()?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .map_err(|e| io::Error::new(e.kind(), format!("open /dev/uinput: {e}")))?;
    let mac = plan.mac;
    let channel = plan.channel;
    // Drop the AP and monitor before releasing the station. Reserve it
    // only once all startup checks and interface creation have succeeded.
    let _paused;
    let io = socket::Socket::bind(plan.start()?, mac)?;
    _paused = pause.then(|| io.interfaces.pause_nm(name)).transpose()?;
    let channels = io.interfaces.channels.clone();
    let mut radio = Wifi::new(mac, channel, io);
    let mut session = Session::new(&mut radio, false, Instant::now(), bonds);
    println!("Experimental Xbox Wi-Fi on {port}, channel {channel}. Ctrl-C to stop.");
    if option == Some("--pair") {
        session.start_pairing(Instant::now())?;
        println!("Hold the pairing button on one controller until the Xbox light flashes rapidly.");
    } else if option == Some("--saved") {
        println!(
            "Saved profile · {} paired device(s). Turn on one controller normally. Leave the dongle unplugged.",
            session.bonds.paired().len()
        );
    } else {
        println!("Pair with xax pair --wait --port {port}");
    }
    let result = channels.guard(&stop, || {
        session.listen(&stop, control.as_mut(), &mut status)
    });
    if let Some(peer) = session.pair.waiter.take() {
        control_socket::reply(
            peer,
            Err(io::Error::other("Wi-Fi session ended during pairing")),
        );
    }
    // There will be no more polls. Send motor stops immediately on exit.
    session.r.stopping = true;
    for (&id, client) in &mut session.clients.0 {
        client.stop_outputs(id, session.r);
    }
    result
}

// The hardware boundary also permits deterministic controller tests with
// no network devices, permissions or radio transmissions.
trait Air {
    fn beacon(&self, pairing: bool) -> io::Result<()>;
    fn transmit(&self, frame: &[u8]) -> io::Result<()>;
}

struct Peer {
    mac: Mac,
    last_seen: Instant,
    sequence: Cell<u16>,
    polls: u32,
    last_poll: Option<(u8, u16)>,
    last_setup_seq: [Option<u16>; 16],
    start_sent: bool,
    next_empty: Option<Instant>,
    null: [u8; 26],
    pending: RefCell<VecDeque<Command>>,
    stalled: Cell<bool>,
    key: Option<ccmp::Key>,
}

struct Command {
    frame: Vec<u8>,
    // Original GIP sequence, available here even after sealing.
    identify_retry: Option<u8>,
}

impl Command {
    fn security_fragment(&self) -> Option<&[u8]> {
        let data = self.frame.get(26..)?;
        (self.frame[1] & 0x40 == 0
            && matches!(data, [6, flags, _, _, ..] if flags & 0x3f == SYSTEM | 0x10))
        .then_some(data)
    }
}

// A controller in power-save mode opens one receive window per uplink.
// Keep only outbound commands here. Inbound input never waits for a poll.
const MAX_PENDING: usize = 16;
// Use the voice access category for short controller commands. On the
// MT7922 the controller answered Identify at TID 6 after TID 0 timed out.
// Set the traffic ID before sealing, as it is part of the CCMP nonce and AAD.
const COMMAND_TID: u8 = 6;
// Once input is ready, sending a QoS null after every wake competes with
// the other pads' uplinks. This only spaces empty replies, never commands,
// input processing, or the radio's own 802.11 acknowledgments.
const EMPTY_INTERVAL: Duration = Duration::from_millis(62);

impl Peer {
    // A delayed completion for another request must not cancel the next
    // command. Only plain Identify has a recognizable TX status here.
    fn acknowledge_identify(&mut self, sequence: u16, request: u8) {
        if self.sequence.get() == sequence.wrapping_add(0x10) {
            self.pending.get_mut().pop_front_if(|cmd| {
                cmd.identify_retry == Some(request) && cmd.frame[1] & 0x40 == 0
            });
        }
    }

    // Empty replies and data use a single sequence space on the Xbox
    // adapter. Assign at delivery, after the queue order is known. CCMP
    // masks these twelve sequence bits out of the authenticated header.
    fn transmit(&self, io: &impl Air, frame: &mut [u8]) -> io::Result<()> {
        let seq = self.sequence.get();
        frame[22..24].copy_from_slice(&seq.to_le_bytes());
        self.sequence.set(seq.wrapping_add(0x10));
        io.transmit(frame)
    }

    fn respond(&mut self, io: &impl Air, now: Instant) -> io::Result<()> {
        self.last_seen = now;
        let mut command = self.pending.get_mut().pop_front();
        if command.is_none() && self.next_empty.is_some_and(|due| now < due) {
            return Ok(());
        }
        let mut null = self.null;
        let frame = match &mut command {
            Some(cmd) => cmd.frame.as_mut_slice(),
            None => &mut null,
        };
        match self.transmit(io, frame) {
            Ok(()) => {
                if frame[0] == 0xc8 && self.next_empty.is_some() {
                    self.next_empty = Some(now + EMPTY_INTERVAL);
                }
                if self.key.is_none()
                    && frame
                        .get(26..)
                        .is_some_and(|body| matches!(body, [5, SYSTEM, _, 1, 0]))
                {
                    self.start_sent = true;
                }
                Ok(())
            }
            // The nonblocking socket can reject a submission under load.
            // Keep the command for the next poll. An empty response expires
            // with this window. Neither should interrupt fresh input.
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(nix::libc::EAGAIN | nix::libc::ENOBUFS)
                ) =>
            {
                if let Some(cmd) = command {
                    self.pending.get_mut().push_front(cmd);
                }
                Ok(())
            }
            other => other,
        }
    }
}

// A reported TX failure is distinct from an absent status. Give delayed
// association requests a chance after all three attempts explicitly failed.
#[derive(Default)]
struct Delivery {
    sent: u8,
    missed: u8,
    acknowledged: bool,
    failed_at: Option<Instant>,
}

const PAIR_ATTEMPTS: u8 = 3;

struct Wifi<T> {
    mac: Mac,
    channel: u8,
    io: T,
    peers: BTreeMap<u8, Peer>,
    delivery: Delivery,
    ack_window: Option<u8>,
    stopping: bool,
}

impl<T: Air> Wifi<T> {
    fn new(mac: Mac, channel: u8, io: T) -> Self {
        Self {
            mac,
            channel,
            io,
            peers: BTreeMap::new(),
            delivery: Delivery::default(),
            ack_window: None,
            stopping: false,
        }
    }

    fn send(&self, peer: Mac, kind: u16, body: &[u8]) -> io::Result<()> {
        self.io.transmit(&wire::frame(kind, self.mac, peer, body))
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    fn receive_wifi<'a>(
        &mut self,
        Incoming { peer, signal, kind }: Incoming<'a>,
        now: Instant,
    ) -> io::Result<Option<Event<'a>>> {
        let Some((&slot, station)) = self.r.peers.iter_mut().find(|(_, p)| p.mac == peer) else {
            return Ok(None);
        };
        let event = match kind {
            // The first TID 7 frame precedes the discovery probe. The
            // adapter starts its replies at the regular TID 1 polls.
            Kind::Poll { tid, seq, retry } => {
                // One poll grants one receive window, even if the radio
                // sends several copies before hearing our ACK.
                if station.last_poll.replace((tid, seq)) == Some((tid, seq)) && retry {
                    return Ok(None);
                }
                station.polls = station.polls.saturating_add(1);
                if station.polls != 1 || tid != 7 || !station.pending.get_mut().is_empty() {
                    station.respond(&self.r.io, now)?;
                    if let Some(client) = self.clients.0.get_mut(&slot) {
                        client.rx_stats.wake(now);
                    }
                }
                None
            }
            Kind::Disconnect => Some(Event::Disassociate(slot, peer)),
            Kind::Confirm => Some(Event::Encrypt(slot, peer)),
            Kind::Data(header, body) if header[1] & 0x40 != 0 => {
                let Some((pn, data)) = station.key.as_ref().and_then(|k| k.open(header, body))
                else {
                    return Ok(None);
                };
                Some(Event::Gip(slot, peer, true, data, signal, Some(pn)))
            }
            Kind::Data(header, body) if station.key.is_none() => {
                // The monitor can see retries that a normal station would
                // suppress. They are not a new wake window or a new GIP
                // message. A first copy may itself have the retry bit set.
                let tid = usize::from(header[24] & 15);
                let seq = u16::from_le_bytes([header[22], header[23]]) >> 4;
                if header[1] & 8 != 0 && station.last_setup_seq[tid] == Some(seq) {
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
                        .is_some_and(|i| (i.vendor(), i.product()) == (0x045e, 0x02d1))
                {
                    let route = super::Route {
                        id: slot,
                        index: 0,
                        transmit: &|bytes| self.r.gip(slot, peer, false, bytes),
                    };
                    ep.acknowledge_start(&route)?;
                }
                Some(Event::Gip(slot, peer, false, body, signal, None))
            }
            _ => None,
        };
        Ok(event)
    }
}

impl<T: Air> Wireless for Wifi<T> {
    fn channel(&self) -> u8 {
        self.channel
    }
    fn usb_stats(&self) -> Option<crate::usb::Stats> {
        None
    }
    // There is no adapter LED. The channel stays pinned even during pairing.
    fn led(&self, _: u8) -> io::Result<()> {
        Ok(())
    }
    fn next_channel(&mut self, _: bool) -> io::Result<()> {
        Ok(())
    }
    fn restore_preferred_channel(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn pairing(&self, enabled: bool) -> io::Result<()> {
        self.io.beacon(enabled)
    }
    fn pair(&mut self, peer: Mac) -> io::Result<()> {
        self.delivery.sent += 1;
        self.send(peer, 0x70, &wire::PAIR_RESPONSE)
    }
    fn associate(&mut self, id: u8, peer: Mac) -> io::Result<()> {
        self.send(peer, 0x10, &wire::ASSOC_RESPONSE)?;
        let mut null = wire::frame(0x02c8, self.mac, peer, &[0, 0]);
        null[2] = 100;
        self.peers.insert(
            id,
            Peer {
                mac: peer,
                last_seen: Instant::now(),
                sequence: Cell::new(0),
                polls: 0,
                last_poll: None,
                last_setup_seq: [None; 16],
                start_sent: false,
                next_empty: None,
                null: null.try_into().unwrap(),
                pending: RefCell::default(),
                stalled: Cell::new(false),
                key: None,
            },
        );
        Ok(())
    }
    fn disassociate(&self, peer: Mac) -> io::Result<()> {
        self.send(peer, 0xa0, &[1, 0])
    }
    fn remove(&mut self, id: u8) -> io::Result<()> {
        self.peers.remove(&id);
        Ok(())
    }
    fn received(&mut self, id: u8, at: Instant, data: &[u8]) -> io::Result<()> {
        // Session has already checked the link state and replay counter.
        if let Some(peer) = self.peers.get_mut(&id) {
            let pending = peer.pending.get_mut();
            // A battery update or input report is a wake, but doesn't mean
            // the pad received Identify. Only primary metadata supersedes it.
            if pending.front().is_some_and(|c| c.identify_retry.is_some()) && has_metadata(data) {
                pending.pop_front();
            }
            // If a setup message requests a GIP ACK, let Session generate
            // it in this same wake. Sending a null now can leave that ACK
            // queued longer than the sender's 100 ms retry interval.
            let needs_ack = pending.is_empty()
                && matches!(data, [cmd, flags, _, _, ..]
                    if (*cmd == 4 || (*cmd == 6 && peer.key.is_none()))
                    && flags & 0x3f == SYSTEM | 0x10);
            // Let GIP validate a late ACK before resending its fragment.
            let late_ack = matches!(data, [1, SYSTEM, _, 9, 0, 6, ..])
                && pending
                    .front()
                    .and_then(Command::security_fragment)
                    .is_some();
            if needs_ack || late_ack {
                self.ack_window = Some(id);
            } else {
                peer.respond(&self.io, at)?;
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
        Ok(())
    }
    fn enable_encryption(&self, id: u8, peer: Mac) -> io::Result<()> {
        let Some(station) = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer && p.key.is_some())
        else {
            return Err(io::Error::other("missing Wi-Fi link key"));
        };
        // The pad has accepted Security Complete. Retire its cleartext
        // retries but keep protected traffic on a duplicate confirmation.
        station
            .pending
            .borrow_mut()
            .retain(|cmd| cmd.frame[1] & 0x40 != 0);
        self.send(peer, 0x70, &wire::ENCRYPT_CONFIRM)
    }
    fn gip(&self, id: u8, peer: Mac, secure: bool, data: &[u8]) -> io::Result<()> {
        let station = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        let encode = || -> io::Result<_> {
            let mut frame = wire::frame(
                if secure { 0x4288 } else { 0x0288 },
                self.mac,
                peer,
                &[COMMAND_TID, 0],
            );
            frame[2] = 160;
            if secure {
                let key = station
                    .key
                    .as_ref()
                    .ok_or_else(|| io::Error::other("missing Wi-Fi link key"))?;
                let header = *frame.first_chunk().unwrap();
                key.seal(&header, data, &mut frame)?;
            } else {
                frame.extend(data);
            }
            Ok(frame)
        };
        if self.stopping {
            return station.transmit(&self.io, &mut encode()?);
        }
        let mut pending = station.pending.borrow_mut();
        // GIP's retry clock starts when it submits a fragment. If the pad
        // misses several wake windows, the original can still be queued.
        // Keep its place, and allow normal retries once it has left the queue.
        if !secure
            && matches!(data, [6, ..] | [1, SYSTEM, _, 9, 0, 4 | 6, ..])
            && pending
                .iter()
                .any(|cmd| cmd.frame[1] & 0x40 == 0 && cmd.frame.get(26..) == Some(data))
        {
            return Ok(());
        }
        let identify = matches!(data, [4, SYSTEM, _, 0]);
        if pending.len() + 1 + usize::from(identify) > MAX_PENDING {
            // A missing peer must never block the others or cause the
            // whole session to exit. Retire just its link on the next tick.
            station.stalled.set(true);
            pending.clear();
        } else if !station.stalled.get() {
            // Only primary Identify gets a second wake window. Seal both
            // copies in order with distinct packet numbers. A response
            // cancels the second copy without reclaiming its number.
            let frame = encode()?;
            let retry = identify.then(encode).transpose()?;
            pending.push_back(Command {
                frame,
                identify_retry: None,
            });
            if let Some(frame) = retry {
                pending.push_back(Command {
                    frame,
                    identify_retry: Some(data[2]),
                });
            }
        }
        Ok(())
    }
}

fn has_metadata(mut data: &[u8]) -> bool {
    // GIP can carry more than one message in the same radio frame.
    while let Some((frame, rest)) = crate::gip::Frame::decode(data) {
        if frame.command == 4
            && frame.valid_flags()
            && frame.endpoint() == 0
            && frame.flags & SYSTEM != 0
            && !frame.payload.is_empty()
        {
            return true;
        }
        data = rest;
    }
    false
}

impl<T: Air> Session<'_, Wifi<T>> {
    fn wifi_packet(&mut self, bytes: &mut [u8], now: Instant) -> io::Result<()> {
        let Some(frame) = frames::parse(bytes, self.r.mac) else {
            return Ok(());
        };
        let peer = frame.peer;
        let invited = self.pair.candidate == Some(peer)
            && self.bonds.invited(peer, now)
            && self.clients.existing_slot(peer).is_none();
        let event = match frame.kind {
            Kind::Sent(Reply::Pairing, acked) if invited => {
                let delivery = &mut self.r.delivery;
                if acked {
                    delivery.acknowledged = true;
                    delivery.failed_at = None;
                    println!("Wi-Fi pairing reply acknowledged. Waiting for association.");
                } else if !delivery.acknowledged && delivery.missed < delivery.sent {
                    delivery.missed += 1;
                    if delivery.missed == PAIR_ATTEMPTS {
                        delivery.failed_at = Some(now);
                        eprintln!("No ACK for any of the {PAIR_ATTEMPTS} Wi-Fi pairing replies.");
                    } else if delivery.sent < PAIR_ATTEMPTS {
                        self.r.pair(peer)?;
                    }
                }
                None
            }
            Kind::Sent(
                stage @ (Reply::Association | Reply::Reassociation | Reply::Encryption),
                acked,
            ) if self.clients.existing_slot(peer).is_some() => {
                println!(
                    "Wi-Fi {stage:?} reply · {}",
                    if acked { "acknowledged" } else { "no ACK" }
                );
                None
            }
            Kind::Sent(Reply::Metadata { sequence, request }, acked) => {
                if let Some(id) = self.clients.existing_slot(peer)
                    && let Some(station) = self.r.peers.get_mut(&id)
                {
                    if acked {
                        station.acknowledge_identify(sequence, request);
                    }
                    println!(
                        "Slot {id} · Wi-Fi metadata request · {} · {} QoS polls",
                        if acked { "acknowledged" } else { "no ACK" },
                        station.polls
                    );
                }
                None
            }
            // A retry from the pad does not extend its invitation, reopen
            // pairing to other devices, or bypass the reply budget.
            Kind::Pair { .. } if invited => {
                if self.r.delivery.sent < PAIR_ATTEMPTS && !self.r.delivery.acknowledged {
                    self.r.pair(peer)?;
                }
                None
            }
            Kind::Pair { retry } if self.pair.accepts(now) => {
                self.r.delivery = Delivery::default();
                let signal = frame
                    .signal
                    .map(|v| format!(" · {v} dBm"))
                    .unwrap_or_default();
                println!("Controller pairing request{signal} · retry flag {retry}");
                Some(Event::Pair(peer))
            }
            Kind::Associate => Some(Event::Associate(peer)),
            // During a gap the pad probes and requests reassociation before
            // starting over. A management frame never resets the keys, CCMP
            // counters, input device or the deadline for fresh traffic.
            Kind::Reassociate if self.clients.existing_slot(peer).is_some() => {
                self.r.send(peer, 0x30, &wire::ASSOC_RESPONSE)?;
                None
            }
            Kind::Probe
                if self.bonds.admits(peer, now)
                    && self.clients.existing_slot(peer).is_none_or(|slot| {
                        self.clients.0[&slot].link == super::Link::Encrypted
                    }) =>
            {
                let beacon = wire::beacon_frame(self.r.mac, self.r.channel, false);
                self.r.send(peer, 0x50, &beacon[24..])?;
                None
            }
            _ => self.receive_wifi(frame, now)?,
        };
        if let Some(event) = event {
            self.handle(Some(event), now)?;
            if let Some(id) = self.r.ack_window.take()
                && let Some(station) = self.r.peers.get_mut(&id)
            {
                // A valid cumulative ACK advances or completes the sender.
                // Invalid ACKs leave its packet, including the retry, intact.
                let current = self
                    .clients
                    .0
                    .get(&id)
                    .and_then(|c| c.endpoints.get(&0))
                    .and_then(|ep| ep.tx.as_ref())
                    .map(crate::gip::Reliable::packet);
                station.pending.get_mut().pop_front_if(|cmd| {
                    cmd.security_fragment()
                        .is_some_and(|fragment| Some(fragment) != current)
                });
                station.respond(&self.r.io, now)?;
            }
        }
        Ok(())
    }

    fn expire_wifi(&mut self, now: Instant) -> io::Result<()> {
        if let Some(at) = self.r.delivery.failed_at
            && now.saturating_duration_since(at) >= Duration::from_secs(2)
        {
            self.r.delivery.failed_at = None;
            if let Some(peer) = self.pair.candidate
                && self.clients.existing_slot(peer).is_none()
            {
                eprintln!("The controller did not associate. Try a different Wi-Fi radio.");
                self.end_pairing(status::PairingFeedback::Failed)?;
            }
        }
        // Idle pads still exchange QoS polls. Only fresh authenticated data
        // or a poll can extend the lifetime of an encrypted link.
        for slot in 1..=super::MAX_SLOTS {
            let (Some(peer), Some(client)) =
                (self.r.peers.get_mut(&slot), self.clients.0.get_mut(&slot))
            else {
                continue;
            };
            if peer.stalled.get() {
                self.link_lost(slot, "Wi-Fi controller transmit queue full")?;
            } else if client.link == super::Link::Encrypted
                && now.saturating_duration_since(peer.last_seen) >= Duration::from_secs(2)
            {
                self.link_lost(slot, "Wi-Fi controller stopped responding")?;
            } else if client.connected() {
                peer.next_empty.get_or_insert(now);
                client.rx_stats.sample_wifi(now);
            }
        }
        Ok(())
    }
}

impl Session<'_, Wifi<socket::Socket>> {
    fn listen(
        &mut self,
        stop: &AtomicBool,
        mut control: Option<&mut control_socket::Server>,
        status: &mut status::Server,
    ) -> io::Result<()> {
        let mut inhibitor = power::Inhibitor::default();
        let mut next_power = Instant::now();
        let mut data = [0; 4096];
        while !stop.load(Ordering::Relaxed) {
            let now = Instant::now();
            if now >= next_power {
                if Path::new(power::SLEEP).is_dir() {
                    return Ok(());
                }
                self.update_power(&mut inhibitor, now);
                self.expire_wifi(now)?;
                next_power = now + power::POLL;
            }
            // No read thread, userspace queue, or batch timer on the input path.
            if let Some(n) = self.r.io.read(&mut data, self.poll_timeout(now))? {
                self.wifi_packet(&mut data[..n], Instant::now())?;
            }
            self.tick()?;
            let now = Instant::now();
            self.service(control.as_deref_mut(), Some(status), now)?;
        }
        Ok(())
    }
}
