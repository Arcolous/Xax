// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Shared session fixtures and the mac80211_hwsim integration entry point.
mod adaptation;
mod channels;
mod discovery;
mod enrollment;
mod handshake;
mod input;
mod invitations;
mod metadata_retry;
mod monitor;
mod queue;
mod reconnect;
mod reply_routing;
mod return_timing;
mod shutdown;
mod stereo;
mod tx_status;
mod uapsd;

use super::hardware::{
    TxCapabilities,
    tests::{FULL_TX, intel_43f0, intel_card, mt7922_card, receiver},
};
use super::peer::{EMPTY_INTERVAL, MAX_PENDING};
use super::*;
use crate::{
    gip, metadata,
    session::{
        Link, ReconnectChannel,
        tests::{GamepadCase, capabilities_reply, expired_request, hello, v2_gamepads},
    },
    wire::tests::AP,
};
use std::cell::{Cell, RefCell};

struct Recording {
    policy: RadioPolicy,
    fast_playback: bool,
    rate: PlaybackRate,
    rejections: RefCell<Vec<Rejection>>,
    cookie: Cell<u64>,
    last_setup: Cell<bool>,
    rates: RefCell<Vec<bool>>,
    playback_attempts: RefCell<Vec<bool>>,
    single_attempt_nulls: Cell<usize>,
    deliveries: RefCell<Vec<ControllerDelivery>>,
    beacons: RefCell<Vec<bool>>,
    changes: RefCell<Vec<(u8, bool)>>,
    tune_error: Cell<Option<i32>>,
    frames: RefCell<Vec<Vec<u8>>>,
    monitor_retries: Cell<u8>,
    monitor_error: Cell<Option<i32>>,
    stations: RefCell<Vec<(Mac, bool)>>,
    async_stations: Arc<std::sync::Mutex<Vec<(Mac, u16)>>>,
    station_error: Cell<Option<i32>>,
    error: Cell<Option<i32>>,
}
impl Default for Recording {
    fn default() -> Self {
        Self {
            policy: RadioPolicy::REFERENCE,
            fast_playback: false,
            rate: PlaybackRate::Normal,
            rejections: RefCell::default(),
            cookie: Cell::default(),
            last_setup: Cell::default(),
            rates: RefCell::default(),
            playback_attempts: RefCell::default(),
            single_attempt_nulls: Cell::default(),
            deliveries: RefCell::default(),
            beacons: RefCell::default(),
            changes: RefCell::default(),
            tune_error: Cell::default(),
            frames: RefCell::default(),
            monitor_retries: Cell::default(),
            monitor_error: Cell::default(),
            stations: RefCell::default(),
            async_stations: Arc::default(),
            station_error: Cell::default(),
            error: Cell::default(),
        }
    }
}

impl Air for Recording {
    fn policy(&self) -> &RadioPolicy {
        &self.policy
    }

    fn fast_playback(&self) -> bool {
        self.fast_playback
    }

    fn adjustable_rate(&self) -> Option<PlaybackRate> {
        self.fast_playback.then_some(self.rate)
    }

    fn rejected(&self, reason: Rejection) {
        if self.policy.diagnostics {
            self.rejections.borrow_mut().push(reason);
        }
    }

    fn beacon(&self, pairing: bool) -> io::Result<()> {
        self.beacons.borrow_mut().push(pairing);
        Ok(())
    }

    fn tune(&self, channel: u8, pairing: bool, scan: &[u8]) -> io::Result<interface::Tuned> {
        interface::restart_scan(
            channel,
            scan,
            |ch| {
                self.changes.borrow_mut().push((ch, pairing));
                if let Some(errno) = self.tune_error.take() {
                    let error = io::Error::from_raw_os_error(errno);
                    return Err(if scan.is_empty() {
                        error
                    } else {
                        interface::beacon_error(ch, error)
                    });
                }
                Ok(())
            },
            || Ok(scan.to_vec()),
        )
    }

    fn reply_worker(&self) -> io::Result<reply_station::Worker> {
        let stations = self.async_stations.clone();
        let mut error = self.station_error.take();
        reply_station::Worker::start("test-replies", move |(mac, aid): (Mac, Option<u16>)| {
            stations
                .lock()
                .unwrap()
                .push((mac, aid.unwrap_or_default()));
            error
                .take()
                .map_or(Ok(()), |e| Err(io::Error::from_raw_os_error(e)))
        })
    }

    fn station_installer(&self) -> io::Result<stations::Installer> {
        let installed = self.async_stations.clone();
        stations::Installer::start("test-station", move |request| {
            installed.lock().unwrap().push(request);
            Ok(())
        })
    }
    fn station_with(
        &self,
        peer: Mac,
        aid: Option<u16>,
        delivery: ControllerDelivery,
    ) -> io::Result<()> {
        self.deliveries.borrow_mut().push(delivery);
        self.stations.borrow_mut().push((peer, aid.is_some()));
        if let Some(errno) = self.station_error.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(())
    }

    fn retry_pairing(&self, frame: &[u8]) -> io::Result<()> {
        self.monitor_retries.set(self.monitor_retries.get() + 1);
        if let Some(errno) = self.monitor_error.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        self.transmit(frame, true, false)
    }

    fn management(&self, frame: &[u8]) -> io::Result<u64> {
        self.transmit(frame, false, false)?;
        self.cookie.set(self.cookie.get() + 1);
        Ok(self.cookie.get())
    }

    fn transmit_playback(&self, frame: &[u8], driver_rate: bool, once: bool) -> io::Result<()> {
        self.playback_attempts.borrow_mut().push(once);
        self.transmit(frame, false, driver_rate)
    }

    fn transmit_null_once(
        &self,
        frame: &[u8; 26],
        setup: bool,
        driver_rate: bool,
    ) -> io::Result<()> {
        assert_eq!(frame[0], 0xc8);
        self.single_attempt_nulls
            .set(self.single_attempt_nulls.get() + 1);
        self.transmit(frame, setup, driver_rate)
    }

    fn transmit(&self, frame: &[u8], setup: bool, driver_rate: bool) -> io::Result<()> {
        self.rates.borrow_mut().push(driver_rate);
        self.last_setup.set(setup);
        if let Some(errno) = self.error.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        self.frames.borrow_mut().push(frame.to_vec());
        Ok(())
    }
}

const FIRST: Mac = [0x7e, 2, 3, 4, 5, 6];
const SECOND: Mac = [0x7e, 6, 5, 4, 3, 2];

#[test]
#[ignore = "requires a disposable guest with mac80211_hwsim, see tests/wifi-hwsim.sh"]
fn linux_wifi_hwsim_status() -> io::Result<()> {
    let simulated = |var| -> io::Result<String> {
        let name = std::env::var(var).unwrap_or_default();
        assert!(interface::valid_name(&name));
        let driver = Path::new("/sys/class/net")
            .join(&name)
            .join("phy80211/device/driver");
        assert!(driver.read_link()?.ends_with("mac80211_hwsim"));
        Ok(name)
    };
    let station = simulated("XAX_HWSIM")?;
    let router = simulated("XAX_HWSIM_ROUTER")?;
    let address = std::fs::read_to_string(format!("/sys/class/net/{router}/address"))?;
    let present = interface::unicast_address(address.trim())?;
    assert_ne!(present, FIRST);
    let mut plan = Plan::inspect(&station, Mode::Dedicated(Some(1)), false)?;
    // Exercise the iwlwifi queue policy on two isolated mac80211 radios.
    plan.setup.policy = intel_card().card_policy(FULL_TX);
    assert_eq!(plan.setup.policy.delivery, ControllerDelivery::DriverUapsd);
    let phy = plan.phy;
    let mac = plan.mac;
    let io = socket::Socket::bind(plan.start()?, mac)?;
    assert!(io.interfaces.feedback.is_some());
    // The router can acknowledge its address. No simulated device owns FIRST.
    for (peer, body) in [
        (FIRST, wire::PAIR_RESPONSE.as_slice()),
        (present, &wire::ENCRYPT_CONFIRM),
    ] {
        let cookie = io.management(&wire::frame(0x70, mac, peer, body))?;
        let mut data = [0; 4096];
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let now = Instant::now();
            assert!(now < deadline, "missing nl80211 management TX status");
            if let (_, Some(socket::Input::Status(report))) =
                io.read_input(&mut data, deadline - now, false)?
            {
                assert_eq!(report.peer, peer);
                assert_eq!(report.cookie, cookie);
                assert_eq!(report.acked, peer == present);
                assert_eq!(
                    matches!(report.reply, Reply::Pairing(_)),
                    body == wire::PAIR_RESPONSE
                );
                break;
            }
        }
    }
    let monitor = simulated("XAX_HWSIM_PEER")?;
    let index = interface::index(&Path::new("/sys/class/net").join(monitor))?;
    let remote = socket::Socket::monitor_fd(index, present, MonitorLayout::Extended)?;
    let mut radio = Wifi::new(mac, vec![1], io);
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([present]));
    s.handle(Some(Event::Associate(present)), Instant::now())?;
    assert!(s.r.stations.owned.contains_key(&present));

    // Enter power save, trigger an empty service period and send Hello.
    // The next TID 1 poll must release the queued TID 6 Identify.
    let mut data = [0; 4096];
    let deadline = Instant::now() + Duration::from_secs(2);
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .expect("missing Xbox frame")
    };
    for (seq, mut request) in [
        packet(present, 0x11c8, &[1, 0]),
        packet(present, 0x11c8, &[1, 0]),
        packet(present, 0x1188, &hello(0, 0x045e, 0x02d1, [1, 1, 279, 2])),
        packet(present, 0x11c8, &[1, 0]),
    ]
    .into_iter()
    .enumerate()
    {
        use nix::sys::socket::{MsgFlags, send};
        use std::os::fd::AsRawFd;
        request[12..18].copy_from_slice(&mac);
        request[24..30].copy_from_slice(&mac);
        request[30] = (seq as u8) << 4;
        request[32] = 1;
        std::thread::sleep(Duration::from_millis(8));
        send(remote.as_raw_fd(), &request, MsgFlags::empty())?;
        loop {
            if let Some(n) = s.r.io.read(&mut data, remaining())?
                && let Ok(frame) = frames::parse(&mut data[..n], mac, MonitorLayout::Extended)
                && frame.peer == present
                && matches!(frame.kind, Kind::Data(..) | Kind::Poll { .. })
            {
                s.wifi_frame(frame, None, Instant::now())?;
                break;
            }
        }
    }
    // Verify reception at the peer, independently of the sender's TX status.
    let mut empty = false;
    loop {
        if let Some(n) = socket::Socket::read_fd(&remote, &mut data, remaining())?
            && let Some((rt, mpdu)) = pairing_lab::air::observed(&data[..n])
            && mpdu.get(10..16) == Some(mac.as_slice())
        {
            // mac80211 marks the end of a service period in QoS Control.
            empty |= mpdu.starts_with(&[0xc8, 2]) && mpdu.get(24).is_some_and(|q| q & 0x10 != 0);
            if let Some((peer, Reply::Metadata { request: 1, .. })) =
                frames::tx_reply(mpdu, mac, rt.flags & 0x20 != 0)
            {
                assert_eq!(peer, present);
                assert_eq!(mpdu[24], COMMAND_TID | 0x10);
                assert!(empty);
                break;
            }
        }
    }
    s.remove(1, "simulated disconnect")?;
    // A leaked entry makes the next NEW_STATION fail with EEXIST.
    assert!(s.r.associate(1, present)?);
    // Exercise the kernel packet socket's size check on the real monitor.
    s.r.install_key(1, &[1; 16], 1)?;
    let peer = &s.r.peers[&1];
    let stereo = gip::packet(0x60, SYSTEM | 1, 1, &[0; 385 * 4]);
    peer.transmit(&s.r.io, &mut peer.encode(mac, true, &stereo)?)?;
    s.r.remove(1)?;
    drop(s);
    drop(radio);
    roam::wait_for_removal(phy)
}

fn packet(src: Mac, kind: u16, bytes: &[u8]) -> Vec<u8> {
    let mut packet = vec![0, 0, 8, 0, 0, 0, 0, 0];
    packet.extend(wire::frame(kind, src, AP, &[]));
    packet[24..30].copy_from_slice(&AP);
    if kind as u8 == 0x88 {
        packet.extend([0; 2]);
    }
    packet.extend(bytes);
    packet
}

fn encrypted(mac: Mac, key: u8, pn: u64, data: &[u8]) -> Vec<u8> {
    protected(mac, &[key; 16], pn, data)
}

fn queued_request(mac: Mac, key: u8, pn: u64, seq: u8) -> io::Result<Vec<u8>> {
    let request = gip::packet(gip::KEEPALIVE, SYSTEM | gip::ACME, seq, &[0]);
    let mut frame = packet(mac, 0x5188, &[]);
    frame[8 + 16] &= !2;
    let header = frame[8..].try_into().unwrap();
    ccmp::Key::new(&[key; 16], pn)?.seal(&header, &request, &mut frame)?;
    Ok(frame)
}

fn protected(mac: Mac, key: &[u8; 16], pn: u64, data: &[u8]) -> Vec<u8> {
    let mut packet = packet(mac, 0x4188, &[]);
    let header = packet[8..].try_into().unwrap();
    ccmp::Key::new(key, pn)
        .unwrap()
        .seal(&header, data, &mut packet)
        .unwrap();
    packet
}

fn poll(s: &mut Session<Wifi<Recording>>, mac: Mac) -> io::Result<()> {
    s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), Instant::now())
}

fn drain(s: &mut Session<Wifi<Recording>>, slot: u8) -> io::Result<()> {
    drain_at(s, slot, Instant::now())
}

fn drain_at(s: &mut Session<Wifi<Recording>>, slot: u8, now: Instant) -> io::Result<()> {
    let peer = &s.r.peers[&slot];
    let mac = peer.mac;
    assert!(peer.tx_failure.get().is_none());
    let count = peer.pending.borrow().len();
    for _ in 0..count {
        s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), now)?;
    }
    assert!(s.r.peers[&slot].pending.borrow().is_empty());
    Ok(())
}

fn finish_install(s: &mut Session<Wifi<Recording>>, at: Instant) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(2);
    while s.r.stations.installing() {
        s.complete_install(at)?;
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    Ok(())
}

fn begin_protected_discovery(
    s: &mut Session<Wifi<Recording>>,
    slot: u8,
    mac: Mac,
    key: u8,
) -> io::Result<()> {
    let identity = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    begin_discovery_for(s, slot, mac, key, 1, &identity, &identify)
}

fn begin_discovery_for(
    s: &mut Session<Wifi<Recording>>,
    slot: u8,
    mac: Mac,
    key: u8,
    auth_version: u8,
    identity: &[u8],
    identify: &[u8],
) -> io::Result<()> {
    s.wifi_packet(&mut packet(mac, 0, &[0; 14]), Instant::now())?;
    finish_install(s, Instant::now())?;
    for body in [identity, identify] {
        s.wifi_packet(&mut packet(mac, 0x1188, body), Instant::now())?;
        drain(s, slot)?;
    }
    confirm_key(s, slot, mac, key, auth_version, Instant::now())
}

// Model the post-Finished state as in the USB session tests.
fn confirm_key(
    s: &mut Session<Wifi<Recording>>,
    slot: u8,
    mac: Mac,
    key: u8,
    auth_version: u8,
    now: Instant,
) -> io::Result<()> {
    let client = s.clients.0.get_mut(&slot).unwrap();
    let primary = client.endpoints.get_mut(&0).unwrap();
    primary.record_input = true;
    primary.auth_version = Some(auth_version);
    client.link = Link::key_installed(3, now);
    s.r.install_key(slot, &[key; 16], 1)?;
    s.wifi_packet(&mut packet(mac, 0x70, &wire::ENCRYPT_CONFIRM), now)?;
    assert!(s.clients.0[&slot].awaiting_discovery());
    Ok(())
}

fn identify(s: &mut Session<Wifi<Recording>>, slot: u8, mac: Mac, key: u8) -> io::Result<()> {
    begin_protected_discovery(s, slot, mac, key)?;
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    drain(s, slot)?;
    s.wifi_packet(&mut encrypted(mac, key, 1, &identify), Instant::now())?;
    drain(s, slot)
}

fn connect(s: &mut Session<Wifi<Recording>>, slot: u8, mac: Mac, key: u8) -> io::Result<()> {
    identify(s, slot, mac, key)?;
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(mac, key, 2, &input), Instant::now())?;
    drain(s, slot)?;
    assert!(s.clients.0[&slot].connected());
    Ok(())
}

// Run the private NetworkManager activation with two established peers,
// then deliver the next encrypted input on each existing association.
pub(super) fn with_live_controllers(
    watch: std::sync::Arc<nm::StationWatch>,
    activate: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 6, 161], Recording::default());
    let mut session = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    session.pair.close();
    let guard = interface::Guard::new(Some(watch.clone()));
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        connect(&mut session, slot, mac, slot)?;
    }
    session.confirm_channel(&guard);
    assert_eq!(watch.live_channel(), Some(36));
    let associations = session.r.io.stations.borrow().clone();
    let beacons = session.r.io.beacons.borrow().clone();
    activate()?;
    assert!(!guard.ended());
    guard.transition(interface::Transition::Shared);
    session.confirm_channel(&guard);
    assert!(guard.playing.load(Ordering::Relaxed));
    assert_eq!(session.r.scan, [36]);
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        let now = Instant::now();
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        session.wifi_packet(&mut encrypted(mac, slot, 3, &input), now)?;
        assert_eq!(session.r.peers[&slot].last_seen, now);
        assert!(session.clients.0[&slot].input_ready());
    }
    assert_eq!(*session.r.io.stations.borrow(), associations);
    assert_eq!(*session.r.io.beacons.borrow(), beacons);
    assert!(session.r.io.changes.borrow().is_empty());
    Ok(())
}

fn begin_security(s: &mut Session<Wifi<Recording>>, slot: u8, peer: Mac) -> io::Result<()> {
    begin_pad_security(s, slot, peer, 0x02d1)
}

fn begin_pad_security(
    s: &mut Session<Wifi<Recording>>,
    slot: u8,
    peer: Mac,
    product: u16,
) -> io::Result<()> {
    s.wifi_packet(&mut packet(peer, 0, &[0; 14]), Instant::now())?;
    for data in [
        hello(0, 0x045e, product, [1, 1, 279, 2]),
        gip::packet(4, SYSTEM, 2, &metadata::gamepad_example((1, 1), 14, false)),
        gip::packet(3, SYSTEM, 3, &[0x80]),
    ] {
        s.wifi_packet(&mut packet(peer, 0x1188, &data), Instant::now())?;
        drain(s, slot)?;
    }
    Ok(())
}

fn tick_security(s: &mut Session<Wifi<Recording>>, now: Instant) -> io::Result<()> {
    let route = super::super::Route {
        transmit: &|data, delivery| s.r.submit_gip(1, FIRST, false, data, delivery),
        id: 1,
        index: 0,
    };
    let client = s.clients.0.get_mut(&1).unwrap();
    client
        .endpoints
        .get_mut(&0)
        .unwrap()
        .tick(&route, &mut s.trigger_test, now, true)
}

fn pairing_status(peer: Mac, seq: u16, ack: bool) -> Vec<u8> {
    let mut status = vec![0, 0, 11, 0, 0, 128, 2, 0, u8::from(!ack), 0, 0];
    let mut response = wire::frame(0x70, AP, peer, &wire::PAIR_RESPONSE);
    response[22..24].copy_from_slice(&(seq << 4).to_le_bytes());
    status.extend(response);
    status
}

fn power_on_request(peer: Mac) -> Vec<u8> {
    packet(peer, 0, &[0x10, 0x0f, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
}

fn encryption_status(mac: Mac, acked: bool) -> Vec<u8> {
    let mut status = vec![0, 0, 11, 0, 0, 128, 2, 0, u8::from(!acked), 0, 0];
    status.extend(wire::frame(0x70, AP, mac, &wire::ENCRYPT_CONFIRM));
    status
}

fn miss_then_ack(s: &mut Session<Wifi<Recording>>, mac: Mac) -> io::Result<()> {
    let reply = wire::frame(0x70, s.r.mac, mac, &wire::ENCRYPT_CONFIRM);
    assert!(s.r.io.frames.borrow().contains(&reply));
    s.r.io.frames.borrow_mut().clear();
    s.wifi_packet(&mut encryption_status(mac, false), Instant::now())?;
    s.wifi_packet(&mut encryption_status(mac, true), Instant::now())?;
    assert_eq!(*s.r.io.frames.borrow(), [reply]);
    Ok(())
}
