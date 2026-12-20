use super::*;
use crate::{
    gip, metadata,
    session::{
        Link, ReconnectChannel,
        tests::{GamepadCase, expired_request, hello, v2_gamepads},
    },
    wire::tests::AP,
};
use std::cell::RefCell;

#[test]
fn sharing_is_the_default_and_dedicated_options_stay_explicit() {
    assert_eq!(card_mode(None, None, false), Some(Mode::Share));
    assert_eq!(
        card_mode(Some(Preference::Shared), None, false),
        Some(Mode::Share)
    );
    assert_eq!(
        card_mode(Some(Preference::Dedicated), None, false),
        Some(Mode::Dedicated(None))
    );
    assert_eq!(card_mode(None, None, true), Some(Mode::Dedicated(None)));
    assert_eq!(
        card_mode(None, Some(36), false),
        Some(Mode::Dedicated(Some(36)))
    );
    assert_eq!(card_mode(Some(Preference::Shared), Some(36), false), None);
    assert_eq!(card_mode(Some(Preference::Shared), None, true), None);
}

#[derive(Default)]
struct Recording {
    generic_card: bool,
    rejections: RefCell<Vec<Rejection>>,
    cookie: Cell<u64>,
    last_setup: Cell<bool>,
    beacons: RefCell<Vec<bool>>,
    changes: RefCell<Vec<(u8, bool)>>,
    tune_error: Cell<Option<i32>>,
    frames: RefCell<Vec<Vec<u8>>>,
    monitor_retries: Cell<u8>,
    stations: RefCell<Vec<(Mac, bool)>>,
    station_error: Cell<Option<i32>>,
    error: Cell<Option<i32>>,
}
impl Air for Recording {
    fn generic_card(&self) -> bool {
        self.generic_card
    }

    fn rejected(&self, reason: Rejection) {
        if self.generic_card {
            self.rejections.borrow_mut().push(reason);
        }
    }

    fn beacon(&self, pairing: bool) -> io::Result<()> {
        self.beacons.borrow_mut().push(pairing);
        Ok(())
    }

    fn tune(&self, channel: u8, pairing: bool) -> io::Result<()> {
        self.changes.borrow_mut().push((channel, pairing));
        if let Some(errno) = self.tune_error.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(())
    }

    fn pairing_station(&self, peer: Mac, add: bool) -> io::Result<()> {
        self.stations.borrow_mut().push((peer, add));
        if let Some(errno) = self.station_error.take() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        Ok(())
    }

    fn retry_pairing(&self, frame: &[u8]) -> io::Result<()> {
        self.monitor_retries.set(self.monitor_retries.get() + 1);
        self.transmit(frame, true)
    }

    fn management(&self, frame: &[u8]) -> io::Result<u64> {
        self.transmit(frame, false)?;
        self.cookie.set(self.cookie.get() + 1);
        Ok(self.cookie.get())
    }

    fn transmit(&self, frame: &[u8], setup: bool) -> io::Result<()> {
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
    let plan = Plan::inspect(&station, Mode::Dedicated(Some(1)), false)?;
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
            if let Some(socket::Input::Status(report)) = io.read_input(&mut data, deadline - now)? {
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
    drop(io);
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

fn protected(mac: Mac, key: &[u8; 16], pn: u64, data: &[u8]) -> Vec<u8> {
    let mut packet = packet(mac, 0x4188, &[]);
    let header = packet[8..].try_into().unwrap();
    ccmp::Key::new(key, pn)
        .unwrap()
        .seal(&header, data, &mut packet)
        .unwrap();
    packet
}

#[test]
fn a_saved_probe_defers_the_idle_scan_without_opening_pairing() -> io::Result<()> {
    let start = Instant::now() - Duration::from_secs(3);
    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), Instant::now())?;
    s.tick()?;
    assert_eq!(s.r.channel(), 36);
    assert!(!s.pair.accepts(Instant::now()));
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    Ok(())
}

#[test]
fn a_rejected_probe_does_not_pin_the_idle_scan() -> io::Result<()> {
    let start = Instant::now() - Duration::from_secs(3);
    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([FIRST]));
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), Instant::now())?;
    s.tick()?;
    assert_eq!(s.r.channel(), 44);
    assert!(s.r.io.frames.borrow().is_empty());
    Ok(())
}

#[test]
fn button_and_command_start_on_preferred_channel_during_idle_scan() -> io::Result<()> {
    for button in [true, false] {
        let mut radio = Wifi::new(AP, vec![48, 1], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([SECOND]));
        s.r.next_channel(false)?;
        assert_eq!(s.r.channel(), 1);
        let now = Instant::now();
        if button {
            s.handle(Some(Event::Button), now)?;
        } else {
            s.adapter_command("pair", now, Vec::new())?;
        }
        assert_eq!(s.r.channel(), 48);
        assert_eq!(s.pair.next_scan, Some(now + Duration::from_secs(15)));
        assert_eq!(s.pair.until, now + Duration::from_secs(60));
        assert_eq!(*s.r.io.beacons.borrow(), [true]);
    }
    Ok(())
}

#[test]
fn directed_probes_advertise_the_open_window_without_admitting_a_controller() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![40, 6], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([SECOND]));
    let mut probe = packet(FIRST, 0x40, &[]);
    s.wifi_packet(&mut probe, Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.handle(Some(Event::Button), Instant::now())?;
    let deadline = s.pair.until;
    for mac in [FIRST, SECOND] {
        let next_scan = s.pair.next_scan;
        s.wifi_packet(&mut packet(mac, 0x40, &[]), Instant::now())?;
        if mac == FIRST {
            assert_eq!(s.pair.next_scan, next_scan);
        }
        let frames = s.r.io.frames.borrow();
        let response = frames.last().unwrap();
        assert_eq!(response[0], 0x50);
        assert_eq!(&response[4..10], &mac);
        assert_eq!(&response[24..], &wire::beacon_frame(AP, 40, true)[24..]);
    }
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert!(s.r.peers.is_empty());
    assert!(!s.bonds.admits(FIRST, Instant::now()));
    assert_eq!(s.pair.until, deadline);
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
    let count = s.r.io.frames.borrow().len();
    s.wifi_packet(&mut probe, Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), count);
    Ok(())
}

#[test]
fn idle_scan_preserves_pairing_and_stays_put_with_active_peers() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 44, 1], Recording::default());
    assert!(radio.tune(6, false).is_err());
    assert!(radio.io.changes.borrow().is_empty());
    radio.next_channel(false)?;
    assert_eq!(radio.channel(), 44);
    radio.next_channel(true)?;
    radio.associate(1, FIRST)?;
    radio.next_channel(true)?;
    radio.restore_preferred_channel()?;
    assert_eq!(radio.channel(), 1);
    radio.remove(1)?;
    radio.restore_preferred_channel()?;
    assert_eq!(radio.channel(), 36);
    assert_eq!(
        &*radio.io.changes.borrow(),
        &[(44, false), (1, true), (36, false)]
    );
    Ok(())
}

#[test]
fn queued_requests_from_the_previous_channel_cannot_stop_a_scan() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 1], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([SECOND]));
    s.start_pairing(now)?;
    s.r.next_channel(true)?;
    let request = |mhz: u16, packet: Vec<u8>| {
        // FLAGS precedes a two-byte aligned CHANNEL and a signed signal.
        let mut frame = vec![0, 0, 15, 0, 0x2a, 0, 0, 0, 0, 0];
        frame.extend(mhz.to_le_bytes());
        frame.extend([0, 0, (-42i8) as u8]);
        frame.extend_from_slice(&packet[8..]);
        frame
    };
    let next = s.pair.next_scan;
    for old in [
        packet(SECOND, 0x40, &[]),
        packet(SECOND, 0, &[0; 14]),
        packet(FIRST, 0x70, &[0x70, 1]),
    ] {
        s.wifi_packet(&mut request(5180, old), now)?;
    }
    assert_eq!(s.pair.next_scan, next);
    assert!(s.pair.candidate.is_none());
    assert!(s.r.peers.is_empty());
    assert!(s.r.io.frames.borrow().is_empty());
    let mut current = request(2412, packet(FIRST, 0x70, &[0x70, 1]));
    assert_eq!(
        frames::parse(&mut current, AP, false).unwrap().signal,
        Some(-42)
    );
    s.wifi_packet(&mut current, now)?;
    assert_eq!(s.pair.candidate, Some(FIRST));
    Ok(())
}

#[test]
fn dedicated_pairing_scan_releases_the_hint_and_uses_the_new_bands_rates() -> io::Result<()> {
    use pairing::Support;
    let mode = Mode::Dedicated(None);
    let scan = mode.scan_order(vec![36, 1, 44], 36);
    let mut radio = Wifi::new(AP, scan, Recording::default());
    radio.pairing_support = Support::select(mode, [false, true], true);
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    let deadline = s.pair.until;
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    assert_eq!(s.r.delivery.station, Some(FIRST));
    s.pair.next_scan = Some(now);
    s.tick()?;
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
    assert_eq!(s.r.delivery.station, None);
    assert_eq!(s.r.channel(), 1);
    assert_eq!(s.r.pairing_support(), Support::ApOnly);
    assert_eq!(s.pair.until, deadline);
    assert!(s.pair.accepts(now));
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
    assert_eq!(s.r.io.monitor_retries.get(), 0);
    assert_eq!(s.pair.candidate, Some(FIRST));
    assert!(s.pair.next_scan.is_none());
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert_eq!(s.r.pairing_support(), Support::Station);
    assert_eq!(*s.r.io.changes.borrow(), [(1, true), (36, false)]);
    Ok(())
}

#[test]
fn dedicated_scan_learns_on_the_card_without_changing_the_borrowed_profile() -> io::Result<()> {
    check_card_scan(Mode::Dedicated(None))
}

#[test]
fn disconnected_shared_scan_learns_without_changing_the_borrowed_profile() -> io::Result<()> {
    check_card_scan(Mode::Independent)
}

fn check_card_scan(mode: Mode) -> io::Result<()> {
    use std::fs;
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-scan-{}", crate::hex(&salt)));
    let card = [0x62, 0x45, 0xbd, 4, 5, 6];
    let mut bonds = Bonds::load(&dir, AP)?;
    let now = Instant::now();
    bonds.invite(FIRST, now);
    assert!(bonds.authorize(
        FIRST,
        Bonds::fixture([FIRST]).credential(FIRST).unwrap(),
        now
    )?);
    let profile = dir.join(crate::hex(&AP));
    let before = fs::read(&profile)?;
    saved::Channel::load(&bonds, AP).remember(6);
    let mut scan = mode.scan_order(vec![36, 1, 40, 6], 36);
    let (writer, first) =
        saved::Channel::prepare(mode, Start::Automatic, &mut scan, &bonds, card, AP);
    assert_eq!(first, Some(ReconnectChannel::Confirmed));
    assert_eq!(scan, [6, 36, 1, 40]);
    let mut writer = writer.unwrap();
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let start = now - Duration::from_secs(16);
    let mut s = Session::new(&mut radio, false, start, bonds);
    s.pair.reconnect_scan(start, first.unwrap());
    assert_eq!(s.pair.next_scan, Some(start + Duration::from_secs(15)));
    s.tick()?;
    assert_eq!(*s.r.io.changes.borrow(), [(36, false)]);
    assert!(!s.snapshot(now).pairing);
    assert!(s.snapshot(now).channel_optimization.is_some());
    let guard = interface::Guard::default();
    s.confirm_channel(&guard);
    writer.remember(guard.confirmed_channel.load(Ordering::Relaxed));
    assert!(!s.bonds.channel_path(card).exists());
    connect(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    writer.remember(guard.confirmed_channel.load(Ordering::Relaxed));
    assert!(s.pair.next_scan.is_none());
    assert_eq!(s.r.scan, [36, 6, 1, 40]);
    assert_eq!(saved::Channel::load(&s.bonds, card).last, Some(36));
    assert_eq!(saved::Channel::load(&s.bonds, AP).last, Some(6));
    assert_eq!(fs::read(&profile)?, before);
    assert_eq!(saved::automatic(&dir, card)?, AP);
    // Once the station connects its channel takes priority over both hints.
    let mut connected = Mode::Share.scan_order(vec![36, 6, 161], 161);
    let (writer, first) = saved::Channel::prepare(
        Mode::Share,
        Start::Automatic,
        &mut connected,
        &s.bonds,
        card,
        AP,
    );
    assert!(writer.is_none() && first.is_none());
    assert_eq!(connected, [161]);
    for start in [Start::Automatic, Start::Saved, Start::TestWake] {
        let mut scan = mode.scan_order(vec![36, 1, 6], 36);
        let (writer, first) = saved::Channel::prepare(mode, start, &mut scan, &s.bonds, card, AP);
        assert_eq!(writer.is_some(), start == Start::Automatic);
        assert_eq!(first, Some(ReconnectChannel::Confirmed));
        assert_eq!(scan[0], 36);
        assert_eq!(scan.len(), if start == Start::TestWake { 1 } else { 3 });
    }
    // A regulatory change can rule out either hint, or both.
    for (mut scan, channel, dwell) in [
        (vec![40, 6], 6, ReconnectChannel::Confirmed),
        (vec![40, 11], 40, ReconnectChannel::Candidate),
    ] {
        let (writer, first) =
            saved::Channel::prepare(mode, Start::Saved, &mut scan, &s.bonds, card, AP);
        assert!(writer.is_none());
        assert_eq!(first, Some(dwell));
        assert_eq!(scan[0], channel);
    }
    fs::remove_dir_all(dir)
}

#[test]
fn saved_profile_reconnect_stays_closed_and_preserves_original_records() -> io::Result<()> {
    use std::fs;
    let mut salt = [0u8; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-wifi-{}", crate::hex(&salt)));
    let native = [0x62, 0x45, 0xbd, 4, 5, 6];
    let other = [0x62, 0x45, 0xbd, 3, 2, 1];
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    let now = Instant::now();
    let save = |addr| -> io::Result<()> {
        let mut bonds = Bonds::load(&dir, addr)?;
        bonds.invite(FIRST, now);
        assert!(bonds.authorize(FIRST, bond, now)?);
        Ok(())
    };
    assert_eq!(saved::automatic(&dir, native)?, native);
    save(native)?;
    assert_eq!(saved::automatic(&dir, native)?, native);
    assert!(saved::select(&dir, native).is_err());
    save(AP)?;
    assert!(saved::automatic(&dir, native).is_err());
    let file = dir.join(crate::hex(&AP));
    let before = fs::read(&file)?;
    let mac = saved::select(&dir, native)?;
    let bonds = Bonds::load(&dir, mac)?;
    assert_eq!(mac, AP);
    let mut radio = Wifi::new(mac, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, now, bonds);
    s.read_only = true;
    for command in ["paired", "test-triggers"] {
        let mut reply = Vec::new();
        s.adapter_command(command, now, &mut reply)?;
        assert!(reply.starts_with(b"OK "), "{command}");
    }
    for command in [
        "pair",
        "pair --wait",
        "unpair 7e0203040506",
        "rename 7e0203040506 pad",
        "rumble 7e0203040506 off",
    ] {
        let mut reply = Vec::new();
        s.adapter_command(command, now, &mut reply)?;
        assert!(reply.starts_with(b"ERR "));
    }
    for mut frame in [
        packet(FIRST, 0x70, &[0x70, 1, 1]),
        packet(SECOND, 0x40, &[]),
        packet(SECOND, 0, &[0; 14]),
    ] {
        s.wifi_packet(&mut frame, now)?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), now)?;
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    assert_eq!(s.r.io.frames.borrow()[0][0], 0x50);
    assert_eq!(&s.r.io.frames.borrow()[1][24..], wire::ASSOC_RESPONSE);
    assert!(s.pair.opened_at.is_none());
    assert!(s.bonds.authorize(FIRST, bond, now)?);
    let mut wrong = bond;
    wrong.fingerprint[1] ^= 1;
    assert!(!s.bonds.authorize(FIRST, wrong, now)?);
    assert!(!s.bonds.authorize(SECOND, bond, now)?);
    assert_eq!(fs::read(file)?, before);
    save(other)?;
    assert!(saved::select(&dir, native).is_err());
    drop(s);
    Bonds::load(&dir, native)?.forget(FIRST)?;
    assert!(saved::automatic(&dir, native).is_err());
    Bonds::load(&dir, other)?.forget(FIRST)?;
    assert_eq!(saved::automatic(&dir, native)?, AP);
    Bonds::load(&dir, AP)?.forget(FIRST)?;
    assert!(saved::automatic(&dir, native).is_err());
    save(native)?;
    assert_eq!(saved::automatic(&dir, native)?, native);
    fs::write(dir.join(crate::hex(&AP)), b"malformed")?;
    assert!(saved::automatic(&dir, native).is_err());
    fs::remove_dir_all(dir)
}

fn poll(s: &mut Session<Wifi<Recording>>, mac: Mac) -> io::Result<()> {
    s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), Instant::now())
}

fn drain(s: &mut Session<Wifi<Recording>>, slot: u8) -> io::Result<()> {
    let peer = &s.r.peers[&slot];
    let mac = peer.mac;
    assert!(!peer.stalled.get());
    let count = peer.pending.borrow().len();
    for _ in 0..count {
        poll(s, mac)?;
    }
    assert!(s.r.peers[&slot].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn enrollment_and_saved_reconnect_verify_finished_and_require_fresh_keys() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Microsoft, case, Miss::None)?;
    }
    Ok(())
}

#[test]
fn missed_pairing_reply_then_fresh_enrollment_and_encrypted_reconnect() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Microsoft, case, Miss::Pairing)?;
    }
    Ok(())
}

#[test]
fn missed_pairing_replies_on_original_xbox_one_then_v1_enrollment_and_reconnect() -> io::Result<()>
{
    let original = (
        0x02d1,
        1,
        1,
        14,
        metadata::gamepad_example((1, 1), 14, false),
    );
    enrollment(
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::Pairing,
    )?;
    enrollment(
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::AllPairing,
    )?;
    enrollment(
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::PowerOn,
    )?;
    enrollment(crate::trust::Issuer::Microsoft, original, Miss::Station)
}

#[test]
fn missed_encryption_reply_during_v2_enrollment_and_saved_reconnect() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Microsoft, case, Miss::Encryption)?;
    }
    Ok(())
}

#[test]
fn first_use_requires_consent_and_encryption_then_recognizes_the_same_key() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Unknown, case, Miss::None)?;
    }
    Ok(())
}

#[derive(PartialEq)]
enum Miss {
    None,
    Pairing,
    AllPairing,
    Station,
    PowerOn,
    Encryption,
}

fn enrollment(
    issuer: crate::trust::Issuer,
    (product, major, minor, length, descriptor): GamepadCase,
    miss: Miss,
) -> io::Result<()> {
    use crate::security::synthetic::prepare_with_issuer;
    use openssl::{
        ec::{EcGroup, EcKey},
        nid::Nid,
    };
    use std::fs;

    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let identity = EcKey::generate(&group)?;
    let original = (product == 0x02d1)
        .then(|| crate::trust::tests::v1_device(issuer))
        .transpose()?;
    let firmware = if original.is_some() {
        [major, minor, 279, 2]
    } else {
        [major, minor, 0, 0]
    };
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-wifi-{}", crate::hex(&salt)));
    let identify = gip::packet(4, SYSTEM, 2, &descriptor);
    let mut previous: Option<Vec<u8>> = None;
    let other_card = [0x62, 1, 2, 3, 4, 5];
    for reconnect in [false, true] {
        let mac = saved::automatic(&dir, AP)?;
        if reconnect {
            assert_eq!(saved::select(&dir, other_card)?, mac);
        }
        // Exercise both bands used in the failed hardware trials.
        let channel = if miss == Miss::AllPairing { 6 } else { 36 };
        let mut radio = Wifi::new(mac, vec![channel], Recording::default());
        radio.pairing_support = pairing::Support::select(
            Mode::Dedicated(Some(channel)),
            [true, true],
            matches!(miss, Miss::Station | Miss::PowerOn),
        );
        let bonds = Bonds::load(&dir, mac)?;
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
        if !reconnect {
            let mut reply = Vec::new();
            s.adapter_command("pair", Instant::now(), &mut reply)?;
            assert!(reply.starts_with(b"OK "));
            if miss == Miss::PowerOn {
                s.wifi_packet(&mut power_on_request(FIRST), Instant::now())?;
                assert_eq!(s.r.delivery.station, Some(FIRST));
                assert!(s.r.io.frames.borrow().is_empty());
                assert!(!s.bonds.admits(FIRST, Instant::now()));
            }
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
            if miss == Miss::PowerOn {
                assert_eq!(s.r.delivery.station, Some(FIRST));
                assert_eq!(
                    *s.r.io.frames.borrow(),
                    [wire::frame(0x70, mac, FIRST, &wire::PAIR_RESPONSE)]
                );
                s.wifi_packet(&mut pairing_status(FIRST, 0, true), Instant::now())?;
                assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
                assert_eq!(s.pair.retry_beacon, None);
                assert_eq!(s.r.delivery.sent, 1);
                assert!(s.bonds.paired().is_empty());
            }
            if matches!(miss, Miss::Pairing | Miss::AllPairing | Miss::Station) {
                s.wifi_packet(&mut pairing_status(FIRST, 14, false), Instant::now())?;
                assert_eq!(s.r.io.monitor_retries.get(), 1);
                if matches!(miss, Miss::AllPairing | Miss::Station) {
                    s.wifi_packet(&mut pairing_status(FIRST, 15, false), Instant::now())?;
                    let prepared = miss == Miss::Station;
                    assert_eq!(s.r.delivery.station, prepared.then_some(FIRST));
                    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
                    s.wifi_packet(&mut pairing_status(FIRST, 16, prepared), Instant::now())?;
                    assert_eq!(s.r.delivery.missed, if prepared { 2 } else { 3 });
                    assert!(s.r.delivery.station.is_none());
                } else {
                    s.wifi_packet(&mut pairing_status(FIRST, 15, true), Instant::now())?;
                }
                assert!(s.bonds.paired().is_empty());
                assert!(s.clients.0.is_empty());
                assert!(s.pair.retry_beacon.is_none());
            }
        }
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        for data in [
            hello(0, 0x045e, product, firmware),
            identify.clone(),
            gip::packet(3, SYSTEM, 3, &[0x80]),
        ] {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
            drain(&mut s, 1)?;
        }
        // Use the existing synthetic device for certificate exchange, then
        // route its Finished proof and all protected reports through Wi-Fi.
        let ep = s
            .clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        ep.record_input = true;
        let auth = ep.security.take().unwrap();
        let (exchange, finish, key) = if let Some(device) = &original {
            let frames = s.r.io.frames.borrow();
            let (host, rest) = gip::Frame::decode(&frames.last().unwrap()[26..]).unwrap();
            assert!(rest.is_empty() && host.command == 6);
            crate::security::tests::prepare_v1(auth, host.payload, issuer, device)?
        } else {
            prepare_with_issuer(auth, &identity, issuer)?
        };
        ep.security = Some(exchange);
        let proof = gip::packet(6, SYSTEM, 10, &finish);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &proof), Instant::now())?;
        assert!(s.clients.0[&1].approval.is_none());
        poll(&mut s, FIRST)?;
        let complete = s.r.io.frames.borrow().last().unwrap().clone();
        assert_eq!(&complete[..2], [0x88, 2]);
        assert_eq!(&complete[26..28], [6, SYSTEM]);
        assert_eq!(&complete[30..], [1, 0]);
        s.wifi_packet(
            &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
            Instant::now(),
        )?;
        if miss == Miss::Encryption {
            // During reconnect, allow the pad to poll away all of the
            // initial encrypted commands before Linux reports the loss.
            if reconnect {
                drain(&mut s, 1)?;
            }
            miss_then_ack(&mut s, FIRST)?;
            if reconnect {
                let ep = s
                    .clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                ep.request = Some(gip::RequestTimer::new(
                    Instant::now() - Duration::from_millis(500),
                ));
                s.tick()?;
                assert!(!s.r.peers[&1].pending.borrow().is_empty());
            }
        }
        drain(&mut s, 1)?;
        assert!(s.clients.0[&1].approval.is_none());
        if issuer == crate::trust::Issuer::Unknown && !reconnect {
            assert!(s.bonds.paired().is_empty());
            let mut tampered = protected(FIRST, &key, 1, &identify);
            *tampered.last_mut().unwrap() ^= 1;
            s.wifi_packet(&mut tampered, Instant::now())?;
            s.wifi_packet(&mut packet(FIRST, 0x1188, &identify), Instant::now())?;
            assert!(s.clients.0[&1].approval.is_none());
        }
        if let Some(mut stale) = previous.take() {
            s.wifi_packet(&mut stale, Instant::now())?;
            assert!(s.clients.0[&1].awaiting_metadata());
        }
        previous = Some(protected(FIRST, &key, 1, &identify));
        s.wifi_packet(&mut protected(FIRST, &key, 1, &identify), Instant::now())?;
        drain(&mut s, 1)?;
        assert_eq!(s.snapshot(Instant::now()).connected, 0);
        let mut report = vec![0; usize::from(length)];
        report[0] = 0x10;
        let input = gip::packet(0x20, 0, 4, &report);
        if issuer == crate::trust::Issuer::Unknown && !reconnect {
            let snapshot = s.snapshot(Instant::now());
            let device = &snapshot.devices[0];
            assert!(device.encrypted);
            assert_eq!(device.state, status::State::AwaitingApproval);
            let prompt = device.approval.as_ref().unwrap();
            assert_eq!(prompt.kind, status::Permission::Device);
            let code = &prompt.request;
            s.wifi_packet(&mut protected(FIRST, &key, 2, &input), Instant::now())?;
            assert!(s.clients.0[&1].endpoints[&0].pad.is_none());
            assert!(s.bonds.paired().is_empty());
            assert!(s.decide("bad", true, Instant::now()).is_err());
            let mut response = Vec::new();
            s.adapter_command(&format!("approve {code}"), Instant::now(), &mut response)?;
            assert!(response.starts_with(b"OK "));
            assert!(s.decide(code, true, Instant::now()).is_err());
            assert!(s.bonds.paired()[&FIRST].chatpad.is_none());
            drain(&mut s, 1)?;
            // The input discarded while awaiting approval cannot be replayed.
            s.wifi_packet(&mut protected(FIRST, &key, 2, &input), Instant::now())?;
            assert!(!s.clients.0[&1].input_ready());
        }
        assert_eq!(s.bonds.paired()[&FIRST].bond.issuer, issuer);
        assert!(s.clients.0[&1].approval.is_none());
        s.wifi_packet(&mut protected(FIRST, &key, 3, &input), Instant::now())?;
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 1);
        assert_eq!(
            view.devices[0].authentication,
            Some(if original.is_some() { 1 } else { 2 })
        );
        assert_eq!(view.pairing_feedback.is_none(), reconnect);
        if reconnect {
            let mut reply = Vec::new();
            s.adapter_command("unpair 1", Instant::now(), &mut reply)?;
            assert_eq!(reply, b"OK Unpaired 7e0203040506");
            assert!(s.r.peers.is_empty());
        }
    }
    // A restart after the last unpair keeps the profile writable and closed.
    assert!(saved::select(&dir, other_card).is_err());
    for card in [AP, other_card] {
        let mac = saved::automatic(&dir, card)?;
        assert_eq!(mac, AP);
        let mut radio = Wifi::new(mac, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::load(&dir, mac)?);
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        assert!(s.r.peers.is_empty());
        s.adapter_command("pair", Instant::now(), Vec::new())?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
        assert!(s.bonds.invited(FIRST, Instant::now()));
    }
    fs::remove_dir_all(dir)
}

fn begin_protected_discovery(
    s: &mut Session<Wifi<Recording>>,
    slot: u8,
    mac: Mac,
    key: u8,
) -> io::Result<()> {
    let identity = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    begin_discovery_for(s, slot, mac, key, &identity, &identify)
}

fn begin_discovery_for(
    s: &mut Session<Wifi<Recording>>,
    slot: u8,
    mac: Mac,
    key: u8,
    identity: &[u8],
    identify: &[u8],
) -> io::Result<()> {
    s.wifi_packet(&mut packet(mac, 0, &[0; 14]), Instant::now())?;
    for body in [identity, identify] {
        s.wifi_packet(&mut packet(mac, 0x1188, body), Instant::now())?;
        drain(s, slot)?;
    }
    // Model the post-Finished state as in the USB session tests.
    let client = s.clients.0.get_mut(&slot).unwrap();
    client.endpoints.get_mut(&0).unwrap().record_input = true;
    client.link = Link::key_installed(3, Instant::now());
    s.r.install_key(slot, &[key; 16], 1)?;
    s.wifi_packet(
        &mut packet(mac, 0x70, &wire::ENCRYPT_CONFIRM),
        Instant::now(),
    )?;
    assert!(s.clients.0[&slot].awaiting_metadata());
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

#[test]
#[ignore = "requires Linux abstract Unix sockets"]
fn linux_status_wifi_pair_wait_and_unpair_use_the_same_writable_profile() -> io::Result<()> {
    use std::{io::Write, net::Shutdown, os::unix::net::UnixStream};

    let port = format!("wifi:test{}", std::process::id());
    let address = control_socket::adapter(&port)?;
    let mut control = control_socket::Server::new(address.clone())?;
    let mut request = |s: &mut Session<Wifi<Recording>>, command: &str| -> io::Result<UnixStream> {
        let mut reader = UnixStream::connect_addr(&address)?;
        reader.set_read_timeout(Some(Duration::from_secs(1)))?;
        reader.write_all(command.as_bytes())?;
        reader.shutdown(Shutdown::Write)?;
        s.service(Some(&mut control), None, Instant::now())?;
        Ok(reader)
    };
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-wifi-control-{}", crate::hex(&salt)));
    let mac = saved::automatic(&dir, AP)?;
    let mut radio = Wifi::new(mac, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::load(&dir, mac)?);
    let waiting = request(&mut s, "pair --wait")?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    assert!(s.bonds.authorize(FIRST, bond, Instant::now())?);
    connect(&mut s, 1, FIRST, 1)?;
    assert!(io::read_to_string(waiting)?.starts_with("OK Paired "));
    assert!(io::read_to_string(request(&mut s, "paired")?)?.contains("7e0203040506"));
    assert_eq!(
        io::read_to_string(request(&mut s, "unpair 1")?)?,
        "OK Unpaired 7e0203040506"
    );
    assert!(Bonds::load(&dir, mac)?.paired().is_empty());
    std::fs::remove_dir_all(dir)
}

#[test]
fn unpair_powers_off_only_the_selected_gamepad_on_its_next_wake() -> io::Result<()> {
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-unpair-{}", crate::hex(&salt)));
    let now = Instant::now();
    let mut bonds = Bonds::load(&dir, AP)?;
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    for mac in [FIRST, SECOND] {
        bonds.invite(mac, now);
        assert!(bonds.authorize(mac, bond, now)?);
    }
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, now, bonds);
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    let mut reply = Vec::new();
    s.adapter_command("unpair 7e0203040506", Instant::now(), &mut reply)?;
    assert_eq!(reply, b"OK Unpaired 7e0203040506");
    assert!(!s.r.peers.contains_key(&1) && !s.clients.0.contains_key(&1));
    assert_eq!(
        Bonds::load(&dir, AP)?
            .paired()
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [SECOND]
    );
    assert!(s.r.io.frames.borrow().is_empty());
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(SECOND, 2, 3, &input), Instant::now())?;
    assert!(s.clients.0[&2].input_ready());
    assert!(s.r.io.frames.borrow().iter().all(|f| f[4..10] == SECOND));
    s.r.io.frames.borrow_mut().clear();
    s.wifi_packet(&mut packet(FIRST, 0x1188, &input), Instant::now())?;
    s.r.io.error.set(Some(nix::libc::EAGAIN));
    poll(&mut s, FIRST)?;
    assert!(s.r.io.frames.borrow().is_empty());
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    assert!(s.r.power_offs.is_empty());
    let mut sent = s.r.io.frames.borrow_mut();
    assert_eq!(sent.len(), 1);
    let (header, body) = sent[0].split_first_chunk_mut::<26>().unwrap();
    assert_eq!(&header[4..10], FIRST);
    let (_, payload) = ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap();
    assert!(matches!(payload, [5, SYSTEM, _, 1, 4]));
    std::fs::remove_dir_all(dir)
}

#[test]
fn unpair_never_powers_off_a_wheel_or_a_later_session() -> io::Result<()> {
    for case in ["wheel", "timeout", "new pairing"] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        if case == "wheel" {
            let client = s.clients.0.get_mut(&1).unwrap();
            let ep = client.endpoints.get_mut(&0).unwrap();
            ep.pad.as_mut().unwrap().profile.layout = metadata::Layout::Wheel;
        }
        s.r.io.frames.borrow_mut().clear();
        s.bonds = Bonds::fixture([]);
        s.disconnect_unpaired(FIRST, "unpaired")?;
        if case == "timeout" {
            s.expire_wifi(Instant::now() + Duration::from_secs(1))?;
        } else if case == "new pairing" {
            s.start_pairing(Instant::now())?;
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
            assert_eq!(s.pair.candidate, Some(FIRST));
        }
        assert!(s.r.power_offs.is_empty());
        poll(&mut s, FIRST)?;
        assert!(s.r.io.frames.borrow().iter().all(|f| f[0] != 0x88));
    }
    Ok(())
}

#[test]
fn saved_candidate_retries_encryption_on_preferred_channel_until_first_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![40, 6], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.start_pairing(Instant::now())?;
    s.pair.next_scan = Some(Instant::now());
    s.tick()?;
    assert_eq!(s.r.channel(), 6);
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
    let deadline = s.pair.until;
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let bond = s.bonds.credential(FIRST).unwrap();
    assert!(s.bonds.authorize(FIRST, bond, Instant::now())?);
    s.clients.0.get_mut(&1).unwrap().link =
        Link::key_installed(3, Instant::now() - Duration::from_secs(5));
    s.r.install_key(1, &[1; 16], 1)?;
    s.tick()?;
    assert!(s.r.peers.is_empty());
    assert_eq!(s.r.channel(), 40);
    assert_eq!(s.pair.feedback, Some(status::PairingFeedback::Verifying));
    assert_eq!(s.pair.until, deadline);
    assert!(!s.pair.accepts(Instant::now()));
    assert!(!s.bonds.invited(FIRST, Instant::now()));
    let mut other = bond;
    other.fingerprint[0] ^= 1;
    assert!(!s.bonds.authorize(FIRST, other, Instant::now())?);
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
    connect(&mut s, 1, SECOND, 2)?;
    assert_eq!(s.pair.feedback, Some(status::PairingFeedback::Verifying));
    connect(&mut s, 2, FIRST, 3)?;
    assert!(matches!(
        s.pair.feedback,
        Some(status::PairingFeedback::Paired { slot: 2, .. })
    ));
    assert_eq!(s.snapshot(Instant::now()).connected, 2);
    Ok(())
}

#[test]
fn verification_retry_respects_stop_and_expiry_without_moving_another_player() -> io::Result<()> {
    for stop in [true, false] {
        let mut radio = Wifi::new(AP, vec![40, 6], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        s.r.next_channel(false)?;
        connect(&mut s, 1, SECOND, 7)?;
        s.handle(Some(Event::Button), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        let bond = s.bonds.credential(FIRST).unwrap();
        assert!(s.bonds.authorize(FIRST, bond, Instant::now())?);
        s.clients.0.get_mut(&2).unwrap().link =
            Link::key_installed(3, Instant::now() - Duration::from_secs(5));
        s.tick()?;
        assert_eq!(s.pair.candidate, Some(FIRST));
        let expected = if stop {
            s.adapter_command("pair --stop", Instant::now(), Vec::new())?;
            status::PairingFeedback::Cancelled
        } else {
            s.pair.until = Instant::now();
            s.tick()?;
            status::PairingFeedback::TimedOut
        };
        assert_eq!(s.pair.candidate, None);
        assert!(s.clients.0[&1].connected());
        assert_eq!(s.r.channel(), 6);
        assert!(s.bonds.credential(FIRST) == Some(bond));
        connect(&mut s, 2, FIRST, 8)?;
        assert_eq!(s.pair.feedback, Some(expected));
    }
    Ok(())
}

#[test]
fn controller_powered_on_after_install_finds_the_saved_channel() -> io::Result<()> {
    let mode = Mode::Receiver {
        ifindex: 7,
        resume: None,
    };
    let mut scan = vec![36, 1, 40, 6, 44, 11];
    let first = mode.prefer_saved(&mut scan, Some(6));
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let start = Instant::now() - Duration::from_secs(10);
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([FIRST]));
    s.pair.reconnect_scan(start, first);
    s.tick()?;
    assert_eq!(s.r.channel(), 6);
    assert!(!s.pair.accepts(Instant::now()));
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), Instant::now())?;
    connect(&mut s, 1, FIRST, 7)?;
    assert!(s.pair.next_scan.is_none());
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn reconnect_scan_expiring_during_setup_restores_only_after_failure() -> io::Result<()> {
    for succeeds in [false, true] {
        let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        s.r.tune(44, false)?;
        s.pair
            .reconnect_scan(Instant::now(), ReconnectChannel::Candidate);
        identify(&mut s, 1, FIRST, 1)?;
        s.pair.until = Instant::now();
        s.tick()?;
        assert_eq!(s.r.channel(), 44);
        if succeeds {
            let input = gip::packet(0x20, 0, 1, &[0; 14]);
            s.wifi_packet(&mut encrypted(FIRST, 1, 2, &input), Instant::now())?;
            assert!(s.clients.0[&1].input_ready());
        }
        let timeout = s.r.peers[&1].last_seen + Duration::from_secs(2);
        assert_eq!(s.expire_wifi(timeout)?, succeeds);
        s.tick()?;
        assert_eq!(s.r.channel(), if succeeds { 44 } else { 36 });
        assert!(s.pair.next_scan.is_none());
        assert!(!s.pair.accepts(Instant::now()));
    }
    Ok(())
}

#[test]
fn loss_before_first_input_does_not_reserve_a_new_gamepad() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    identify(&mut s, 1, FIRST, 1)?;
    assert!(!s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    assert!(s.clients.0.is_empty());
    assert!(s.reconnects.0.iter().all(|p| p.pad.is_none()));
    Ok(())
}

#[test]
fn reconnect_in_another_slot_replaces_the_old_input_name() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.link_lost(1, "test")?;
    assert!(s.reconnects.0[0].pad.is_some());

    // Another player took slot 1 while the gamepad was disconnected.
    s.clients
        .0
        .insert(1, crate::session::Client::new(SECOND, Link::Encrypted));
    identify(&mut s, 2, FIRST, 2)?;
    let ep = &s.clients.0[&2].endpoints[&0];
    assert!(ep.pad.is_some() && ep.reserved_until.is_none());
    assert!(s.reconnects.0.is_empty());
    Ok(())
}

#[test]
fn rejoining_gamepad_expires_while_waiting_for_first_input() -> io::Result<()> {
    for tick_first in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        s.link_lost(1, "test")?;
        let paused = s.reconnects.0[0].pad.as_mut().unwrap();
        paused.pad.event_path = Some("/dev/input/event1".into());
        identify(&mut s, 1, FIRST, 2)?;
        let ep = s
            .clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        assert!(ep.reserved_until.is_some());
        assert!(ep.pad.as_ref().unwrap().event_path.is_some());
        ep.reserved_until = Some(Instant::now());
        if tick_first {
            s.tick()?;
            assert!(
                s.snapshot(Instant::now()).devices[0]
                    .endpoint
                    .event_path
                    .is_none()
            );
        }
        let input = gip::packet(0x20, 0, 1, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 2, 2, &input), Instant::now())?;
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 1);
        assert!(view.devices[0].endpoint.event_path.is_none());
        assert_eq!(view.devices[0].wireless.as_ref().unwrap().input_reports, 1);
    }
    Ok(())
}

#[test]
fn metadata_timeout_requests_one_fresh_association_only_for_a_saved_pad() -> io::Result<()> {
    for (saved, protected) in [(false, false), (true, false), (true, true)] {
        let mut radio = Wifi::new(AP, vec![11, 36], Recording::default());
        let mut bonds = Bonds::fixture([FIRST].into_iter().chain(saved.then_some(SECOND)));
        if !saved {
            bonds.invite(SECOND, Instant::now());
        }
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
        connect(&mut s, 1, FIRST, 1)?;
        if protected {
            begin_protected_discovery(&mut s, 2, SECOND, 2)?;
        } else {
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
            s.wifi_packet(&mut packet(SECOND, 0x1188, &hello), Instant::now())?;
        }
        let ep = s
            .clients
            .0
            .get_mut(&2)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        assert!(ep.request.is_some());
        ep.request = Some(expired_request());
        s.r.io.frames.borrow_mut().clear();
        s.tick()?;
        s.tick()?;
        assert!(s.clients.0[&1].input_ready());
        assert!(!s.r.peers.contains_key(&2));
        assert!(s.r.io.changes.borrow().is_empty());
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(saved));
        if saved {
            assert_eq!(
                s.r.io.frames.borrow()[0],
                wire::frame(0xa0, AP, SECOND, &[1, 0])
            );
            connect(&mut s, 2, SECOND, 3)?;
            assert_eq!(s.snapshot(Instant::now()).connected, 2);
        }
    }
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
        transmit: &|data| s.r.gip(1, FIRST, false, data),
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

#[test]
fn original_pad_pauses_reporting_before_security_even_when_sticks_are_moving() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    for seq in 1..=125 {
        let report = gip::packet(0x20, 0, seq, &[seq; 14]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &report), Instant::now())?;
    }
    let frames = s.r.io.frames.borrow();
    let commands: Vec<_> = frames
        .iter()
        .filter(|f| f[0] == 0x88)
        .map(|f| &f[26..])
        .filter(|p| matches!(p[0], 5 | 6))
        .collect();
    assert!(matches!(
        &commands[..],
        [
            [5, SYSTEM, _, 1, 0],
            [5, SYSTEM, _, 1, 1],
            [6, 0x30, 1, 58, ..],
        ]
    ));
    let ep = &s.clients.0[&1].endpoints[&0];
    assert!(ep.pad.is_none() && ep.security_sequence == 1);
    assert_eq!(ep.auth_deadline, deadline);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert_eq!(s.snapshot(Instant::now()).connected, 0);
    Ok(())
}

#[test]
fn other_gamepads_keep_their_original_start_sequence() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_pad_security(&mut s, 1, FIRST, 0x02ea)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(&frames.last().unwrap()[26..30], [6, 0x30, 1, 58]);
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.get(26..), Some([5, SYSTEM, _, 1, 1])))
    );
    Ok(())
}

#[test]
fn hello_fragment_retires_the_read_even_if_delivery_ack_was_lost() -> io::Result<()> {
    for acknowledged in [true, false] {
        let mut radio = Wifi::new(AP, vec![11], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_security(&mut s, 1, FIRST)?;
        let response = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &response), Instant::now())?;
        drain(&mut s, 1)?;
        let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
        let ack = gip::packet(1, SYSTEM, 2, &[0, 6, SYSTEM, 14, 0, 0, 0, 14, 0]);
        if acknowledged {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
        } else {
            // A late fragment of a different response cannot cancel the read.
            let stale = [6, 0xf0, 6, 8, 90, 0, 0xc2, 0, 3, 0, 84, 3, 1];
            s.wifi_packet(&mut packet(FIRST, 0x1188, &stale), Instant::now())?;
            assert!(s.clients.0[&1].endpoints[&0].tx.is_some());
        }
        // Real reassociation: device response #8 answered host request #2.
        let hello = crate::security::tests::client_data(2, 1, &[7; 80]);
        let mut first = vec![6, 0xf0, 8, 58, 90];
        first.extend(&hello[..58]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &first), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
        let later = Instant::now() + Duration::from_secs(3);
        tick_security(&mut s, later)?;
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), later)?;
        assert!(!s.expire_wifi(later)?);
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[26..30],
            [1, SYSTEM, 8, 9]
        );
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.tx.is_none());
        assert_eq!(ep.auth_deadline, deadline);
        let mut last = vec![6, 0xb0, 8, 32, 58];
        last.extend(&hello[58..]);
        for data in [last, vec![6, 0xa0, 8, 0, 90]] {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &data), later)?;
        }
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.security_sequence, 3);
        assert_eq!(
            ep.security.as_ref().unwrap().waiting_for(),
            "device certificate"
        );
        assert!(s.r.peers[&1].key.is_none());
    }
    Ok(())
}

#[test]
fn device_ack_supersedes_a_queued_hello_retry_in_the_same_wake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    // The transport ACK was lost. A retry is waiting for a poll when
    // the controller's actual security response arrives.
    let tx = s.clients.0[&1].endpoints[&0].tx.as_ref().unwrap();
    s.r.gip(1, FIRST, false, tx.packet())?;
    let reply = gip::packet(6, SYSTEM | 0x10, 1, &[0, 0xc1, 0, 1, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
    let ack = [1, SYSTEM, 1, 9, 0, 6, SYSTEM, 6, 0, 0, 0, 0, 0];
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], ack);
    drain(&mut s, 1)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..30],
        [6, 0x30, 2, 14]
    );
    assert!(s.r.peers[&1].key.is_none());
    Ok(())
}

#[test]
fn delayed_hello_ack_cannot_advance_the_v2_handshake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_pad_security(&mut s, 1, FIRST, 0x02ea)?;
    let ack = |seq| gip::packet(6, 0x30, seq, &[0, 0xc1, 0, 1, 0, 0]);
    let mut upgrade = crate::security::tests::client_data(2, 2, &[0; 80]);
    upgrade[3] = 0x22;
    // The device's sequence is independent and can wrap on reconnect.
    for data in [ack(254), gip::packet(6, 0x30, 255, &upgrade)] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
        drain(&mut s, 1)?;
    }
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(254)), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.security_sequence, 3);
    assert_eq!(ep.auth_deadline, deadline);
    assert_eq!(
        ep.security.as_ref().unwrap().waiting_for(),
        "Hello acknowledgment"
    );
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(1)), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.security_sequence, 4);
    assert_eq!(ep.security.as_ref().unwrap().waiting_for(), "device Hello");
    Ok(())
}

#[test]
fn ignored_security_message_does_not_consume_the_reply_sequence() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    let stale = gip::packet(6, 0x30, 1, &[0, 0xc2, 0, 2, 0, 4, 2, 1, 0, 0]);
    let reply = gip::packet(6, 0x30, 1, &[0, 0xc1, 0, 1, 0, 0]);
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &stale), Instant::now())?;
    assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
    for _ in 0..2 {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[26..30],
            [1, SYSTEM, 1, 9]
        );
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.security.as_ref().unwrap().waiting_for(), "device Hello");
        assert_eq!(ep.security_sequence, 2);
        drain(&mut s, 1)?;
    }
    Ok(())
}

#[test]
fn failed_security_reply_releases_only_a_saved_peers_association() -> io::Result<()> {
    for saved in [true, false] {
        let mut radio = Wifi::new(AP, vec![11, 36], Recording::default());
        let mut bonds = Bonds::fixture([FIRST].into_iter().chain(saved.then_some(SECOND)));
        if !saved {
            bonds.invite(SECOND, Instant::now());
        }
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
        connect(&mut s, 1, FIRST, 1)?;
        begin_security(&mut s, 2, SECOND)?;
        let before = s.bonds.credential(SECOND);
        s.r.io.frames.borrow_mut().clear();
        let invalid = gip::packet(6, 0x30, 1, &[0, 0xc1, 0, 2, 0, 0]);
        s.wifi_packet(&mut packet(SECOND, 0x1188, &invalid), Instant::now())?;
        s.tick()?;
        assert!(!s.r.peers.contains_key(&2));
        assert!(s.clients.0[&1].input_ready());
        assert!(s.r.io.changes.borrow().is_empty());
        assert!(s.bonds.credential(SECOND) == before);
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(saved));
        if saved {
            assert_eq!(
                s.r.io.frames.borrow()[0],
                wire::frame(0xa0, AP, SECOND, &[1, 0])
            );
        }
        assert!(
            s.last_disconnect
                .as_ref()
                .unwrap()
                .ends_with("(security exchange failed)")
        );
        if saved {
            // A fresh association can reuse the slot, but it still needs
            // a new exchange before any input is accepted.
            begin_security(&mut s, 2, SECOND)?;
            let ep = &s.clients.0[&2].endpoints[&0];
            assert_eq!(
                ep.security.as_ref().unwrap().waiting_for(),
                "Hello acknowledgment"
            );
            assert!(s.r.peers[&2].key.is_none());
            assert_eq!(s.snapshot(Instant::now()).connected, 1);
            assert!(s.clients.0[&1].input_ready());
        }
    }
    Ok(())
}

#[test]
fn stalled_saved_handshake_requests_a_fresh_association_only_for_that_peer() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 1], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    begin_security(&mut s, 2, SECOND)?;
    let deadline = s.clients.0[&2].endpoints[&0].auth_deadline;
    let invalid = gip::packet(1, SYSTEM, 1, &[0, 6, SYSTEM, 59, 0, 0, 0, 58, 0]);
    s.wifi_packet(&mut packet(SECOND, 0x1188, &invalid), Instant::now())?;
    assert_eq!(s.clients.0[&2].endpoints[&0].auth_deadline, deadline);
    // This acknowledges all 58 bytes of the host Hello. The controller
    // must still send a separate security reply before we advance.
    let ack = gip::packet(1, SYSTEM, 1, &[0, 6, SYSTEM, 58, 0, 0, 0, 58, 0]);
    let delivered = Instant::now();
    s.wifi_packet(&mut packet(SECOND, 0x1188, &ack), delivered)?;
    // This first Hello acknowledgment can take over two seconds. Neither
    // its transport ACK nor ongoing wakes shorten its four-second window.
    let later = delivered + Duration::from_secs(3);
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), later)?;
    }
    assert!(!s.expire_wifi(later)?);
    let ep = s
        .clients
        .0
        .get_mut(&2)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    assert!(ep.tx.is_none());
    assert_eq!(ep.auth_deadline, deadline);
    assert_eq!(
        ep.security.as_ref().unwrap().waiting_for(),
        "Hello acknowledgment"
    );
    assert!(s.r.peers[&2].key.is_none());
    ep.auth_deadline = Some(Instant::now());
    s.r.io.frames.borrow_mut().clear();
    s.tick()?;
    assert!(s.clients.0[&1].connected());
    assert!(!s.r.peers.contains_key(&2));
    assert_eq!(
        *s.r.io.frames.borrow(),
        [wire::frame(0xa0, AP, SECOND, &[1, 0])]
    );
    assert!(s.r.io.changes.borrow().is_empty());
    connect(&mut s, 2, SECOND, 2)?;
    assert_eq!(s.snapshot(Instant::now()).connected, 2);
    Ok(())
}

#[test]
fn only_completed_protected_discovery_can_replace_the_receivers_preference() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 1, 44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    let confirmed = &guard.confirmed_channel;
    s.r.next_channel(false)?;
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 0);
    begin_protected_discovery(&mut s, 1, FIRST, 7)?;
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 0);
    drain(&mut s, 1)?;
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    s.wifi_packet(&mut encrypted(FIRST, 7, 1, &identify), Instant::now())?;
    drain(&mut s, 1)?;
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 0);
    assert!(s.pair.next_scan.is_some());
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 7, 2, &input), Instant::now())?;
    assert!(s.pair.next_scan.is_none());
    assert_eq!(s.r.scan, [36, 1, 44]);
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 1);
    assert_eq!(s.r.scan, [1, 36, 44]);
    assert_eq!(s.r.channel(), 1);
    assert!(s.pair.next_scan.is_none());
    assert_eq!(*s.r.io.changes.borrow(), [(1, false)]);
    Ok(())
}

#[test]
fn repeated_timeouts_start_a_closed_scan_and_only_input_confirms_the_new_channel() -> io::Result<()>
{
    let scan = Mode::Dedicated(None).scan_order(vec![36, 1, 44], 36);
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    let saved = || guard.confirmed_channel.load(Ordering::Relaxed);
    for key in [1, 2] {
        connect(&mut s, 1, FIRST, key)?;
        s.confirm_channel(&guard);
        assert_eq!(saved(), 36);
        assert!(s.pair.next_scan.is_none());
        assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
        if key == 1 {
            assert!(s.r.io.changes.borrow().is_empty());
        }
    }
    let view = s.snapshot(Instant::now());
    assert_eq!(view.channel, Some(1));
    assert!(!view.pairing);
    assert_eq!(
        view.offline[0].history.recent_disconnects[0].channel,
        Some(36)
    );
    let change = view.channel_optimization.unwrap().last_change.unwrap();
    assert_eq!((change.from_channel, change.to_channel), (36, 1));
    assert_eq!(change.reason, status::ChannelReason::RepeatedLoss);
    assert_eq!(*s.r.io.changes.borrow(), [(1, false)]);
    s.confirm_channel(&guard);
    assert_eq!(saved(), 36);
    assert!(s.pair.reconnecting && s.pair.next_scan.is_some());
    connect(&mut s, 1, FIRST, 3)?;
    assert!(s.pair.next_scan.is_none());
    s.confirm_channel(&guard);
    assert_eq!(saved(), 1);
    assert_eq!(s.r.scan, [1, 36, 44]);
    assert_eq!(
        s.snapshot(Instant::now()).devices[0]
            .wireless
            .as_ref()
            .unwrap()
            .history
            .reconnects,
        2
    );
    Ok(())
}

#[test]
fn failed_dedicated_retune_never_reports_or_saves_a_switch() -> io::Result<()> {
    let scan = Mode::Dedicated(None).scan_order(vec![36, 1, 40], 36);
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    connect(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    connect(&mut s, 1, FIRST, 2)?;
    s.r.io.tune_error.set(Some(nix::libc::EBUSY));
    let err = s
        .expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ResourceBusy);
    assert_eq!(*s.r.io.changes.borrow(), [(1, false)]);
    let snapshot = s.snapshot(Instant::now());
    assert_eq!(snapshot.channel, Some(36));
    assert!(snapshot.channel_optimization.unwrap().last_change.is_none());
    assert!(s.pair.next_scan.is_none());
    s.confirm_channel(&guard);
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 36);
    Ok(())
}

#[test]
fn shared_scan_timing_tracks_ready_controllers_only() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.shared = true;
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.passive = Some(Default::default());
    s.pair.close();
    let guard = interface::Guard::default();
    let playing = |s: &mut Session<Wifi<Recording>>| {
        s.confirm_channel(&guard);
        guard.playing.load(Ordering::Relaxed)
    };
    assert!(!playing(&mut s));
    begin_protected_discovery(&mut s, 1, FIRST, 1)?;
    assert!(!playing(&mut s));
    s.remove(1, "incomplete setup")?;
    connect(&mut s, 1, FIRST, 2)?;
    s.read_only = true;
    assert!(!playing(&mut s));
    s.read_only = false;
    assert!(playing(&mut s));
    connect(&mut s, 2, SECOND, 3)?;
    s.remove(1, "controller reported inactive status")?;
    assert!(playing(&mut s));
    s.remove(2, "controller reported inactive status")?;
    assert!(!playing(&mut s));
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn same_channel_reconnect_keeps_live_controllers_and_only_scans_offline() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.shared = true;
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.passive = Some(Default::default());
    s.pair.close();
    let watch = std::sync::Arc::new(nm::StationWatch::new(true));
    let guard = interface::Guard::new(Some(watch.clone()));
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        connect(&mut s, slot, mac, slot)?;
    }
    s.confirm_channel(&guard);
    assert!(guard.playing.load(Ordering::Relaxed));
    assert_eq!(watch.live_channel(), Some(161));
    let associations = s.r.io.stations.borrow().clone();
    let beacons = s.r.io.beacons.borrow().clone();
    guard.transition(interface::Transition::Independent(
        Mode::Independent.scan_order(vec![36, 1, 161], 161),
    ));
    s.confirm_channel(&guard);
    assert_eq!(s.r.scan, [161, 36, 1]);
    assert!(!s.r.shared && s.passive.is_none() && s.optimizer.is_some());
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 161);
    assert!(s.pair.next_scan.is_none());
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        let last = s.r.peers[&slot].last_seen;
        let now = last + Duration::from_millis(8);
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(&mut encrypted(mac, slot, 2, &input), now)?;
        assert_eq!(s.r.peers[&slot].last_seen, last);
        s.wifi_packet(&mut encrypted(mac, slot, 3, &input), now)?;
        assert_eq!(s.r.peers[&slot].last_seen, now);
        assert!(s.clients.0[&slot].input_ready());
    }
    for pn in 4..=5 {
        guard.transition(interface::Transition::Shared);
        s.confirm_channel(&guard);
        assert!(s.r.shared && s.passive.is_some() && s.optimizer.is_none());
        assert_eq!(s.r.scan, [161]);
        assert_eq!(watch.live_channel(), Some(161));
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
        assert!(s.pair.next_scan.is_none());
        for (slot, mac) in [(1, FIRST), (2, SECOND)] {
            let last = s.r.peers[&slot].last_seen;
            let now = last + Duration::from_millis(8);
            let input = gip::packet(0x20, 0, pn, &[0; 14]);
            s.wifi_packet(&mut encrypted(mac, slot, u64::from(pn - 1), &input), now)?;
            assert_eq!(s.r.peers[&slot].last_seen, last);
            s.wifi_packet(&mut encrypted(mac, slot, u64::from(pn), &input), now)?;
            assert_eq!(s.r.peers[&slot].last_seen, now);
            assert!(s.clients.0[&slot].input_ready());
        }
        guard.transition(interface::Transition::Independent(vec![161, 36, 1]));
        s.confirm_channel(&guard);
        assert!(!s.r.shared && s.passive.is_none() && s.optimizer.is_some());
    }
    assert_eq!(*s.r.io.stations.borrow(), associations);
    assert_eq!(*s.r.io.beacons.borrow(), beacons);
    assert!(s.r.io.changes.borrow().is_empty());
    s.remove(2, "controller reported inactive status")?;
    for attempt in 0..2 {
        if attempt == 1 {
            connect(&mut s, 1, FIRST, 4)?;
        }
        s.confirm_channel(&guard);
        assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    }
    s.confirm_channel(&guard);
    assert_eq!(watch.live_channel(), None);
    assert_eq!(*s.r.io.changes.borrow(), [(36, false)]);
    assert!(s.pair.reconnecting);
    Ok(())
}

#[test]
fn shared_mode_measures_stable_and_stalled_windows_without_retuning() -> io::Result<()> {
    use status::ChannelQuality::{Degraded, Stable};
    let mut radio = Wifi::new(
        AP,
        Mode::Share.scan_order(vec![36, 1, 161], 161),
        Recording::default(),
    );
    radio.shared = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.passive = Some(Default::default());
    s.pair.close();
    connect(&mut s, 1, FIRST, 1)?;
    let start = Instant::now();
    let guard = interface::Guard::default();
    let mut power = power::Inhibitor::default();
    for n in 0..=3125 {
        let now = start + Duration::from_millis(n * 8);
        if n > 0 && (n < 1875 || !(20..30).contains(&(n % 625))) {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        }
        if n % 25 == 0 {
            assert!(!s.expire_wifi(now)?);
            s.maintenance(&mut power, now);
            s.confirm_channel(&guard);
        }
        if n % 625 == 0 {
            let view = s.snapshot(now);
            let passive = view.passive_channel.unwrap();
            assert_eq!(passive.windows, n / 625);
            let expected = match n / 625 {
                0..=2 => None,
                3 | 4 => Some(Stable),
                _ => Some(Degraded),
            };
            assert_eq!(passive.quality, expected);
            assert_eq!(guard.passive_quality(), expected);
            assert_eq!(view.channel, Some(161));
            assert!(view.channel_optimization.is_none());
            assert!(s.pair.next_scan.is_none());
        }
    }
    let view = s.snapshot(start + Duration::from_secs(25));
    assert_eq!(view.passive_channel.unwrap().stalled_windows, 2);
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
    assert!(s.r.io.changes.borrow().is_empty());
    assert_eq!(view.connected, 1);
    Ok(())
}

#[test]
fn shared_link_losses_only_count_after_input_and_never_start_a_search() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    radio.shared = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.passive = Some(Default::default());
    s.pair.close();
    begin_protected_discovery(&mut s, 1, FIRST, 1)?;
    assert!(!s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    connect(&mut s, 1, FIRST, 2)?;
    s.remove(1, "controller reported inactive status")?;
    assert_eq!(
        s.snapshot(Instant::now())
            .passive_channel
            .unwrap()
            .link_losses,
        0
    );
    for key in [3, 4] {
        connect(&mut s, 1, FIRST, key)?;
        assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
        let view = s.snapshot(Instant::now());
        let passive = view.passive_channel.unwrap();
        assert_eq!(passive.link_losses, u64::from(key - 2));
        assert_eq!(
            passive.quality,
            (key == 4).then_some(status::ChannelQuality::Degraded)
        );
        assert!(view.channel_optimization.is_none());
        assert!(s.pair.next_scan.is_none() && !view.pairing);
        assert!(s.r.io.changes.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn repeated_wake_gaps_do_not_switch_a_live_or_idle_controller_until_loss() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44, 6], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut power = power::Inhibitor::default();
    for n in 0..=1250 {
        if n != 0 && !(20..30).contains(&(n % 625)) {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at(n * 8))?;
        }
        if n % 25 == 0 {
            assert!(!s.expire_wifi(at(n * 8))?);
            s.maintenance(&mut power, at(n * 8));
        }
    }
    let view = s.snapshot(at(10_000));
    let wireless = view.devices[0].wireless.as_ref().unwrap();
    assert_eq!(wireless.history.health_history.len(), 2);
    for sample in &wireless.history.health_history {
        assert_eq!(sample.report_hz, 0.);
        assert_eq!(sample.wake_hz, Some(123.));
        assert_eq!(sample.max_wake_interval_us, Some(88_000));
    }
    assert_eq!(wireless.wifi_polling.unwrap().max_us, 8000);
    assert!(s.r.io.changes.borrow().is_empty());
    assert!(s.expire_wifi(at(12_000))?);
    assert_eq!(*s.r.io.changes.borrow(), [(6, false)]);
    let change = s
        .snapshot(at(12_000))
        .channel_optimization
        .unwrap()
        .last_change
        .unwrap();
    assert_eq!(change.reason, status::ChannelReason::WakeGaps);
    // An unsuccessful search must still restore the original preference.
    s.pair.until = Instant::now();
    s.tick()?;
    assert_eq!(s.r.channel(), 44);
    assert!(s.pair.next_scan.is_none());
    Ok(())
}

#[test]
fn fixed_channels_pairing_other_players_and_setup_failures_never_arm_optimization() -> io::Result<()>
{
    for mode in [Mode::Share, Mode::Dedicated(Some(44))] {
        let mut scan = mode.scan_order(vec![36, 1, 44], 44);
        let bonds = Bonds::fixture([FIRST]);
        let (writer, first) =
            saved::Channel::prepare(mode, Start::Normal, &mut scan, &bonds, AP, AP);
        assert!(writer.is_none() && first.is_none());
        let mut radio = Wifi::new(AP, scan, Recording::default());
        radio.shared = mode == Mode::Share;
        let mut card = Session::new(&mut radio, false, Instant::now(), bonds);
        card.start_pairing(Instant::now())?;
        card.pair.next_scan = Some(Instant::now());
        card.tick()?;
        card.end_pairing(status::PairingFeedback::Cancelled)?;
        for key in [1, 2] {
            connect(&mut card, 1, FIRST, key)?;
            assert!(card.expire_wifi(Instant::now() + Duration::from_secs(3))?);
        }
        assert_eq!(card.r.channel(), 44);
        assert!(card.snapshot(Instant::now()).channel_optimization.is_none());
        assert!(card.r.io.changes.borrow().is_empty());
    }

    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    let trigger_test = Session::new(&mut radio, true, Instant::now(), Bonds::fixture([FIRST]));
    assert!(trigger_test.optimizer.is_none());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    for key in [1, 2] {
        begin_protected_discovery(&mut s, 1, FIRST, key)?;
        assert!(!s.expire_wifi(Instant::now() + Duration::from_secs(3))?);
    }
    s.start_pairing(Instant::now())?;
    for key in [3, 4] {
        connect(&mut s, 1, FIRST, key)?;
        assert!(s.expire_wifi(Instant::now() + Duration::from_secs(3))?);
        assert!(s.pair.opened_at.is_some());
    }
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    connect(&mut s, 1, FIRST, 5)?;
    for key in [6, 7] {
        connect(&mut s, 2, SECOND, key)?;
        let later = Instant::now() + Duration::from_secs(3);
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), later)?;
        assert!(!s.expire_wifi(later)?);
        assert!(s.clients.0[&1].input_ready());
    }
    // The first eligible loss must still be a first loss.
    assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    assert!(s.r.io.changes.borrow().is_empty());
    assert!(s.pair.next_scan.is_none());
    Ok(())
}

#[test]
fn channel_storage_is_per_receiver_and_never_changes_a_bond() -> io::Result<()> {
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-channels-{}", crate::hex(&salt)));
    let mut bonds = Bonds::load(&dir, AP)?;
    let other = [0x62, 2, 3, 4, 5, 6];
    let now = Instant::now();
    bonds.invite(FIRST, now);
    assert!(bonds.authorize(
        FIRST,
        Bonds::fixture([FIRST]).credential(FIRST).unwrap(),
        now
    )?);
    let profile = dir.join(crate::hex(&AP));
    let before = fs::read(&profile)?;
    let file = bonds.channel_path(AP);
    let mut hint = saved::Channel::load(&bonds, AP);
    assert!(hint.last.is_none());
    hint.remember(0);
    assert!(!file.exists());
    hint.remember(1);
    let inode = file.metadata()?.ino();
    assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
    hint.remember(1);
    assert_eq!(file.metadata()?.ino(), inode);
    let reloaded = Bonds::load(&dir, AP)?;
    assert_eq!(saved::Channel::load(&reloaded, AP).last, Some(1));
    assert_eq!(saved::Channel::load(&reloaded, other).last, None);
    hint.remember(165);
    assert_eq!(saved::Channel::load(&reloaded, AP).last, Some(165));
    assert_eq!(saved::select(&dir, [0x62; 6])?, AP);
    for bad in [
        "",
        "1\n2",
        "invalid",
        "256",
        "165\nextra",
        "1\n1234",
        "+1",
        "00001",
    ] {
        fs::write(&file, bad)?;
        assert!(saved::Channel::load(&reloaded, AP).last.is_none());
    }
    fs::remove_file(&file)?;
    symlink(&profile, &file)?;
    assert!(saved::Channel::load(&reloaded, AP).last.is_none());
    let tmp = file.with_added_extension("new");
    symlink(&profile, &tmp)?;
    hint.remember(36);
    assert_eq!(fs::read(&profile)?, before);
    fs::remove_file(&tmp)?;
    fs::hard_link(&profile, &tmp)?;
    hint.remember(44);
    assert_eq!(fs::read(&profile)?, before);
    fs::remove_dir_all(dir)
}

#[test]
fn only_invited_controller_can_associate_and_cancellation_removes_it() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
    let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
    let mut assoc = packet(FIRST, 0, &[0; 14]);
    s.wifi_packet(&mut request, Instant::now())?;
    s.wifi_packet(&mut assoc, Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.start_pairing(Instant::now())?;
    s.wifi_packet(&mut request, Instant::now())?;
    assert_eq!(*s.r.io.beacons.borrow(), [true, false]);
    let until = s.pair.until;
    s.wifi_packet(&mut request, Instant::now())?;
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
    assert_eq!(s.pair.until, until);
    assert_eq!(s.pair.candidate, Some(FIRST));
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    let mut status = vec![0, 0, 13, 0, 4, 0x80, 2, 0, 12, 0, 1, 0, 0];
    status.extend(&s.r.io.frames.borrow()[0]);
    s.wifi_packet(&mut status, Instant::now())?;
    assert_eq!(s.r.delivery.missed, 1);
    status[10] = 0;
    s.wifi_packet(&mut status, Instant::now())?;
    assert!(s.r.delivery.acknowledged);
    assert!(s.r.peers.is_empty());
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
    s.wifi_packet(&mut assoc, Instant::now())?;
    assert_eq!(s.r.peers.len(), 1);
    assert_eq!(s.r.peers[&1].mac, FIRST);
    assert_eq!(&s.r.io.frames.borrow()[0][24..], wire::PAIR_RESPONSE);
    assert_eq!(&s.r.io.frames.borrow()[2][24..], wire::ASSOC_RESPONSE);
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    s.wifi_packet(&mut assoc, Instant::now())?;
    assert!(s.r.peers.is_empty());
    Ok(())
}

fn pairing_status(peer: Mac, seq: u16, ack: bool) -> Vec<u8> {
    let mut status = vec![0, 0, 11, 0, 0, 128, 2, 0, u8::from(!ack), 0, 0];
    let mut response = wire::frame(0x70, AP, peer, &wire::PAIR_RESPONSE);
    response[22..24].copy_from_slice(&(seq << 4).to_le_bytes());
    status.extend(response);
    status
}

#[test]
fn pairing_retry_trial_rejects_a_remembered_receiver_and_unrelated_pad() -> io::Result<()> {
    let native = [0x62, 0x45, 0xbd, 4, 5, 6];
    let trial = pairing_lab::new_address(&std::env::temp_dir(), native, AP)?;
    assert_ne!(trial, AP);
    assert_ne!(trial, native);
    assert_eq!(&trial[..3], &native[..3]);
    let mut radio = Wifi::new(trial, vec![161], Recording::default());
    radio.trial_peers = Some(vec![FIRST]);
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    let addressed = |peer, kind, bytes: &[u8]| {
        let mut data = packet(peer, kind, bytes);
        data[12..18].copy_from_slice(&trial);
        data[24..30].copy_from_slice(&trial);
        data
    };
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_packet(&mut addressed(SECOND, 0x70, &[0x70, 1]), now)?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut addressed(FIRST, 0x70, &[0x70, 1]), now)?;
    assert_eq!(
        s.r.io.frames.borrow()[0],
        wire::frame(0x70, trial, FIRST, &wire::PAIR_RESPONSE)
    );
    s.wifi_packet(&mut pairing_status(FIRST, 1, true), now)?;
    assert!(!s.r.delivery.acknowledged);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let mut mixed = addressed(FIRST, 0, &[0; 14]);
    mixed[24..30].copy_from_slice(&AP);
    s.wifi_packet(&mut mixed, now)?;
    assert!(s.r.peers.is_empty());
    s.wifi_packet(&mut addressed(FIRST, 0, &[0; 14]), now)?;
    assert_eq!(s.r.peers[&1].mac, FIRST);
    assert_eq!(
        s.r.io.frames.borrow()[1],
        wire::frame(0x10, trial, FIRST, &wire::ASSOC_RESPONSE)
    );
    assert!(s.bonds.paired().is_empty());
    Ok(())
}

#[test]
fn pairing_retry_reports_only_present_tx_details() {
    let mut frame = wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE);
    frame[22..24].copy_from_slice(&(17u16 << 4).to_le_bytes());
    for (rt, rate, retries) in [
        (vec![0, 0, 10, 0, 0, 128, 0, 0, 1, 0], None, None),
        (vec![0, 0, 11, 0, 0, 128, 2, 0, 1, 0, 0], None, Some(0)),
        (vec![0, 0, 11, 0, 0, 128, 2, 0, 1, 0, 3], None, Some(3)),
        (
            vec![0, 0, 13, 0, 4, 128, 2, 0, 12, 0, 1, 0, 0],
            Some(12),
            Some(0),
        ),
        (
            vec![0, 0, 14, 0, 4, 128, 3, 0, 11, 0, 1, 0, 2, 7],
            Some(11),
            Some(7),
        ),
    ] {
        let mut packet = [rt.as_slice(), &frame].concat();
        let Kind::Sent(Reply::Pairing(tx), false) =
            frames::parse(&mut packet, AP, false).unwrap().kind
        else {
            panic!("missing pairing TX status");
        };
        assert_eq!(
            (tx.sequence, tx.rate_500kbps, tx.retries),
            (17, rate, retries)
        );
        if rate == Some(11) {
            assert!(tx.to_string().contains("5.5 Mb/s"));
        }
        assert_eq!(
            tx.to_string().contains("no rate data"),
            rate.is_none() && retries == Some(0)
        );
        packet[rt.len() + 22] |= 1; // nonzero fragment number
        assert!(frames::parse(&mut packet, AP, false).is_err());
    }
    for rt in [
        &[0, 0, 6, 0, 0, 128][..],            // truncated presence word
        &[0, 0, 10, 0, 0, 128, 2, 0, 1, 0],   // missing retry count
        &[0, 0, 10, 0, 0, 128, 0, 128, 1, 0], // unhandled extension
    ] {
        assert!(frames::parse(&mut [rt, &frame].concat(), AP, false).is_err());
    }
}

#[test]
fn monitor_rejections_have_one_reason_and_do_not_advance_the_session() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![36, 44],
        Recording {
            generic_card: true,
            ..Recording::default()
        },
    );
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    let poll = packet(FIRST, 0x01c8, &[1, 0]);
    let mut old = vec![0, 0, 12, 0, 8, 0, 0, 0, 0x64, 0x14, 0, 0];
    old.extend_from_slice(&poll[8..]);
    let mut foreign = poll.clone();
    foreign[12] ^= 1;
    let mut aggregate = packet(FIRST, 0x0188, &[]);
    aggregate[8 + 24] = 0x80;
    let mut padded = vec![0, 0, 9, 0, 2, 0, 0, 0, 0x20];
    padded.extend_from_slice(&packet(FIRST, 0x0188, &[0])[8..]);
    let bad = [
        (vec![0; 4], Rejection::Radiotap),
        (vec![0, 0, 9, 0, 2, 0, 0, 0, 0x40], Rejection::BadFcs),
        (vec![0, 0, 10, 0, 0, 128, 0, 0, 8, 0], Rejection::TxFlags),
        (vec![0, 0, 10, 0, 0, 128, 0, 0, 0, 0], Rejection::TxCopy),
        (poll[..30].to_vec(), Rejection::ShortFrame),
        (foreign, Rejection::Address),
        (packet(FIRST, 0x05c8, &[1, 0]), Rejection::FrameControl),
        (packet(FIRST, 0x0108, &[]), Rejection::Unsupported),
        (packet(FIRST, 0x01c8, &[0]), Rejection::PollLength),
        (aggregate, Rejection::Aggregated),
        (padded, Rejection::Padding),
        (old, Rejection::OldChannel),
        (poll.clone(), Rejection::UnknownPeer),
    ];
    for (mut data, reason) in bad {
        s.wifi_packet(&mut data, now)?;
        assert_eq!(s.r.io.rejections.take(), [reason]);
    }
    assert!(s.r.peers.is_empty());
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    s.wifi_packet(&mut encrypted(FIRST, 1, 1, &[]), now)?;
    s.wifi_packet(&mut poll.clone(), now)?;
    s.wifi_packet(&mut packet(FIRST, 0x09c8, &[1, 0]), now)?;
    s.wifi_packet(&mut packet(FIRST, 0x0188, &[]), now)?;
    s.wifi_packet(&mut packet(FIRST, 0x0988, &[]), now)?;
    assert_eq!(s.r.peers[&1].polls, 1);
    assert_eq!(
        s.r.io.rejections.take(),
        [
            Rejection::NoKey,
            Rejection::RepeatPoll,
            Rejection::RepeatSetup
        ]
    );
    Ok(())
}

#[test]
fn rejected_data_does_not_prevent_subsequent_authenticated_input() -> io::Result<()> {
    for generic_card in [true, false] {
        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                generic_card,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 2, 3, &input), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0x0188, &input), Instant::now())?;
        let expected = [Rejection::InvalidProtected, Rejection::UnexpectedClear];
        assert_eq!(
            s.r.io.rejections.take(),
            if generic_card { &expected[..] } else { &[] }
        );
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
        s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    }
    Ok(())
}

#[test]
fn generic_tx_status_walks_aligned_fields_and_rejects_ambiguous_reports() {
    let mut frame = wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE);
    frame[22..24].copy_from_slice(&(31u16 << 4).to_le_bytes());
    frame.extend([0; 4]); // FCS
    let mut rt = [0u8; 48];
    rt[2] = 48;
    rt[4..8].copy_from_slice(&0x8003_bfffu32.to_le_bytes());
    // Two presence words, padding to TSFT, flags, rate, channel, FHSS,
    // signal/noise, quality, attenuation, power and antenna information.
    rt[12..24].fill(0xff);
    rt[24] = 0x10;
    rt[25] = 12;
    rt[26..28].copy_from_slice(&5180u16.to_le_bytes());
    rt[32] = (-57i8) as u8;
    rt[44..48].copy_from_slice(&[4, 0, 9, 7]);
    let mut data = [&rt[..], &frame].concat();
    assert!(frames::parse(&mut data, AP, false).is_err());
    let parsed = frames::parse(&mut data, AP, true).unwrap();
    assert_eq!(
        (parsed.peer, parsed.signal, parsed.mhz),
        (FIRST, None, None)
    );
    let Kind::Sent(Reply::Pairing(tx), true) = parsed.kind else {
        panic!("missing aligned delivery status");
    };
    assert_eq!(
        (tx.sequence, tx.rate_500kbps, tx.retries),
        (31, Some(12), Some(7))
    );
    for n in 0..rt.len() {
        let mut short = [&rt[..n], &frame].concat();
        short[2] = n as u8;
        assert!(frames::parse(&mut short, AP, true).is_err(), "length {n}");
    }
    for (index, bit) in [
        (5, 0x40), // RX_FLAGS as well as TX_FLAGS
        (7, 0x20),
        (7, 0x40),
        (8, 1),     // namespace or additional field set
        (24, 0x40), // BADFCS
        (44, 8),
        (44, 16),
        (44, 32),
        (45, 1), // no ACK, injection or unknown
        (48 + 10, 1),
        (48 + 16, 1),
        (48 + 24, 1), // foreign or wrong response
    ] {
        let mut bad = data.clone();
        bad[index] ^= bit;
        assert!(frames::parse(&mut bad, AP, true).is_err(), "{index} {bit}");
    }
    // A TX copy addressed like an incoming controller data cannot be input.
    let poll = packet(FIRST, 0x01c8, &[0, 0]);
    let mut copy = [&rt[..], &poll[8..], &[0; 4]].concat();
    assert!(frames::parse(&mut copy, AP, true).is_err());
}

#[test]
fn generic_ht_vht_and_he_metadata_preserve_tx_outcomes_and_protected_input() -> io::Result<()> {
    // Synthetic MCS, VHT and HE fields come after TX_FLAGS and DATA_RETRIES.
    // None supplies the legacy RATE byte. Keep all three outside the MPDU.
    for (field, tail) in [
        (19, &[7, 0, 6][..]),
        (21, &[0, 0, 0, 0, 0x61, 0, 0, 0, 0, 0, 0, 0]),
        (23, &[0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0]),
    ] {
        let capture = |bits: u32, fields: &[u8], frame: &[u8]| {
            let mut data = vec![0; 8];
            data[4..8].copy_from_slice(&(bits | (1 << field)).to_le_bytes());
            data.extend(fields);
            if field != 19 && !data.len().is_multiple_of(2) {
                data.push(0x30);
            }
            data.extend(tail);
            data[2] = data.len() as u8;
            data.extend(frame);
            data.extend([0; 4]);
            data
        };
        let reply = wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE);
        for failure in [0, 1] {
            // FLAGS, ANTENNA, TX_FLAGS, DATA_RETRIES.
            let mut data = capture(0x28802, &[0x10, 1, failure, 0, 3], &reply);
            assert!(frames::parse(&mut data, AP, false).is_err());
            let Kind::Sent(Reply::Pairing(tx), ack) =
                frames::parse(&mut data, AP, true).unwrap().kind
            else {
                panic!("missing pairing report")
            };
            assert_eq!(
                (tx.rate_500kbps, tx.retries, ack),
                (None, Some(3), failure == 0)
            );
            data[10] |= 0x20;
            assert!(frames::parse(&mut data, AP, true).is_err());
        }

        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                generic_card: true,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        let mut frame = encrypted(FIRST, 1, 3, &input);
        frame.splice(8 + 26..8 + 26, [0x55, 0xaa]);
        // FLAGS, alignment, CHANNEL, signal, ANTENNA, RX_FLAGS. The
        // two bytes of DATA_PAD are outside the authenticated payload.
        let mut data = capture(
            0x482a,
            &[0x30, 0, 0x3c, 0x14, 0, 0, 205, 1, 0, 0],
            &frame[8..],
        );
        let parsed = frames::parse(&mut data, AP, true).unwrap();
        assert_eq!((parsed.mhz, parsed.signal), (Some(5180), Some(-51)));
        let mut bad = data.clone();
        bad[8] ^= 0x20;
        s.wifi_packet(&mut bad, Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
        for _ in 0..2 {
            s.wifi_packet(&mut data.clone(), Instant::now())?;
        }
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    }
    Ok(())
}

#[test]
fn generic_tx_alignment_skips_odd_padding_and_preserves_failure() {
    let frame = wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM);
    // Antenna number, nonzero padding byte and aligned TX_FLAGS.
    let rt = [0, 0, 12, 0, 0, 0x88, 0, 0, 1, 0x30, 1, 0];
    let mut data = [&rt[..], &frame].concat();
    assert!(matches!(
        frames::parse(&mut data, AP, true).unwrap().kind,
        Kind::Sent(Reply::Encryption, false)
    ));
    assert!(frames::parse(&mut data, AP, false).is_err());
}

fn power_on_request(peer: Mac) -> Vec<u8> {
    packet(peer, 0, &[0x10, 0x0f, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
}

#[test]
fn pairing_station_power_on_requires_an_idle_eligible_card_and_an_open_window() -> io::Result<()> {
    use pairing::Support::*;
    let t = Instant::now();
    for support in [Receiver, ApOnly, MonitorRetry, Station] {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.pairing_support = [support; 2];
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([SECOND]));
        s.wifi_packet(&mut power_on_request(FIRST), t)?;
        s.start_pairing(t)?;
        let deadline = s.pair.until;
        let scan = s.pair.next_scan;
        for index in [4, 16, 24, 26, 37] {
            let mut different = power_on_request(FIRST);
            different[8 + index] ^= 1;
            s.wifi_packet(&mut different, t)?;
        }
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), t)?;
        s.wifi_packet(&mut power_on_request(FIRST), deadline)?;
        assert!(s.r.io.stations.borrow().is_empty());
        assert!(s.r.io.frames.borrow().is_empty());
        assert_eq!(s.pair.next_scan, scan);
        // A saved controller can reconnect normally. No setup work is
        // added for a second controller during that player's handshake.
        s.wifi_packet(&mut power_on_request(SECOND), t)?;
        assert!(s.clients.existing_slot(SECOND).is_some());
        s.wifi_packet(&mut power_on_request(FIRST), t)?;
        assert!(s.r.io.stations.borrow().is_empty());
        s.remove(1, "test")?;
        s.wifi_packet(&mut power_on_request(FIRST), t)?;
        assert_eq!(s.r.delivery.station, (support == Station).then_some(FIRST));
        assert_eq!(s.pair.until, deadline);
        assert!(s.pair.accepts(t));
        assert!(!s.bonds.admits(FIRST, t));
        s.end_pairing(status::PairingFeedback::Cancelled)?;
    }
    Ok(())
}

#[test]
fn pairing_station_power_on_never_reserves_the_invitation_or_renews_the_window() -> io::Result<()> {
    for finish in [
        "other", "missed", "cancel", "sleep", "expire", "reopen", "rejected",
    ] {
        let t = Instant::now();
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        s.start_pairing(t)?;
        let until = s.pair.until;
        for peer in [FIRST, FIRST, SECOND] {
            s.wifi_packet(&mut power_on_request(peer), t)?;
        }
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        assert!(s.r.io.frames.borrow().is_empty());
        assert_eq!(s.pair.candidate, None);
        assert_eq!(s.pair.until, until);
        assert_eq!(s.pair.retry_beacon, None);
        assert!(s.clients.0.is_empty());
        let request = |peer| packet(peer, 0x70, &[0x70, 1, 1]);
        match finish {
            "other" => {
                s.wifi_packet(&mut request(SECOND), t)?;
                assert_eq!(s.pair.candidate, Some(SECOND));
                assert!(!s.bonds.admits(FIRST, t));
                assert_eq!(&s.r.io.frames.borrow()[0][4..10], &SECOND);
            }
            "missed" => {
                s.wifi_packet(&mut request(FIRST), t)?;
                s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
                s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
                assert_eq!(s.pair.retry_beacon.map(|b| b.until), Some(until));
                assert_eq!(s.pair.restart_seconds(t), Some(60));
                s.wifi_packet(&mut request(FIRST), t)?;
                s.wifi_packet(&mut pairing_status(FIRST, 2, true), t)?;
            }
            "cancel" => s.end_pairing(status::PairingFeedback::Cancelled)?,
            "sleep" => s.prepare_sleep()?,
            "expire" => s.expire_pairing_delivery(until)?,
            "reopen" => s.start_pairing(until)?,
            "rejected" => {
                s.r.io.error.set(Some(nix::libc::EBUSY));
                s.wifi_packet(&mut request(FIRST), t)?;
                assert!(s.pair.accepts(t));
                assert!(!s.bonds.admits(FIRST, t));
            }
            _ => unreachable!(),
        }
        assert_eq!(s.r.delivery.station, None, "{finish}");
        assert_eq!(
            *s.r.io.stations.borrow(),
            [(FIRST, true), (FIRST, false)],
            "{finish}"
        );
    }
    Ok(())
}

#[test]
fn pairing_station_power_on_refusal_never_claims_an_existing_station() -> io::Result<()> {
    let t = Instant::now();
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
    s.start_pairing(t)?;
    s.r.io.station_error.set(Some(nix::libc::EEXIST));
    s.wifi_packet(&mut power_on_request(FIRST), t)?;
    s.wifi_packet(&mut power_on_request(FIRST), t)?;
    assert_eq!(s.r.delivery.station, None);
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), t)?;
    assert_eq!(s.pair.candidate, Some(FIRST));
    s.wifi_packet(&mut pairing_status(FIRST, 0, true), t)?;
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
    Ok(())
}

#[test]
fn pairing_station_belongs_only_to_the_invited_pad_and_is_always_released() -> io::Result<()> {
    for finish in [
        "ack",
        "association",
        "cancel",
        "suspend",
        "timeout",
        "reopen",
        "missed",
        "missing_status",
    ] {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let t = Instant::now();
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        let request = |peer| packet(peer, 0x70, &[0x70, 1, 1]);
        s.wifi_packet(&mut request(FIRST), t)?;
        assert!(s.r.io.frames.borrow().is_empty());
        s.start_pairing(t)?;
        let window = s.pair.until;
        s.wifi_packet(&mut request(FIRST), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        s.wifi_packet(&mut pairing_status(SECOND, 1, false), t)?;
        assert!(s.r.io.stations.borrow().is_empty());
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        assert_eq!(s.pair.retry_beacon.map(|b| b.until), Some(window));
        assert_eq!(s.r.delivery.sent, 2);
        let later = t + Duration::from_secs(25);
        s.expire_wifi(later)?;
        let view = s.snapshot(later);
        assert!(!view.pairing);
        assert_eq!(view.pairing_restart_seconds, Some(35));
        s.wifi_packet(&mut request(SECOND), later)?;
        s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), later)?;
        assert!(!s.bonds.admits(SECOND, later));
        assert_eq!(s.r.delivery.sent, 2);
        assert!(!s.pair.accepts(later));
        match finish {
            "cancel" => s.end_pairing(status::PairingFeedback::Cancelled)?,
            "reopen" => s.start_pairing(later)?,
            "suspend" => s.prepare_sleep()?,
            "timeout" => {
                s.expire_wifi(window)?;
            }
            _ => {
                s.wifi_packet(&mut request(FIRST), later)?;
                assert_eq!(s.r.delivery.sent, 3);
                assert_eq!(s.r.io.monitor_retries.get(), 1);
                assert_eq!(s.r.io.frames.borrow()[0], s.r.io.frames.borrow()[2]);
                assert_eq!(s.pair.retry_beacon, None);
                if finish == "missing_status" {
                    s.expire_wifi(window)?;
                } else if finish == "association" {
                    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), later)?;
                } else {
                    s.wifi_packet(&mut pairing_status(FIRST, 2, finish == "ack"), later)?;
                }
            }
        }
        assert_eq!(s.r.delivery.station, None, "{finish}");
        assert!(
            s.snapshot(later).pairing_restart_seconds.is_none(),
            "{finish}"
        );
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
        assert!(s.bonds.paired().is_empty());
        assert_eq!(s.snapshot(later).connected, 0);
    }
    Ok(())
}

#[test]
fn pairing_station_survives_monitor_refusal_and_delayed_feedback() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let t = Instant::now();
    let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
    s.start_pairing(t)?;
    let window = s.pair.until;
    let mut request = packet(FIRST, 0x70, &[0x70, 1]);
    s.wifi_packet(&mut request, t)?;
    s.r.io.error.set(Some(nix::libc::EOPNOTSUPP));
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
    let later = t + Duration::from_secs(7);
    s.expire_wifi(later)?;
    assert!(s.pair.retry_beacon.is_none());
    assert!(s.r.io.stations.borrow().is_empty());
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), later)?;
    assert_eq!(s.pair.retry_beacon.map(|b| b.until), Some(window));
    assert_eq!(s.r.delivery.station, Some(FIRST));
    s.wifi_packet(&mut request, later)?;
    s.wifi_packet(&mut pairing_status(FIRST, 2, true), later)?;
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    assert_eq!(s.r.delivery.station, None);
    Ok(())
}

#[test]
#[ignore = "requires Linux Unix socket writes"]
fn linux_status_wifi_pairing_station_explains_restart_before_completion() -> io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixStream;
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let t = Instant::now();
    let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
    let (client, server) = UnixStream::pair()?;
    client.set_nonblocking(true)?;
    s.wait_for_pairing(t, server)?;
    s.wifi_packet(&mut power_on_request(FIRST), t)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), t)?;
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
    let mut line = String::new();
    let mut reader = BufReader::new(client);
    reader.read_line(&mut line)?;
    assert!(line.starts_with("INFO Prepared a directed reply."));
    line.clear();
    reader.read_line(&mut line)?;
    assert!(line.starts_with("INFO Controller address learned."));
    let deadline = s.pair.until;
    let (late, server) = UnixStream::pair()?;
    late.set_nonblocking(true)?;
    s.wait_for_pairing(t + Duration::from_secs(20), server)?;
    assert_eq!(s.pair.until, deadline);
    let mut reader = BufReader::new(late);
    line.clear();
    reader.read_line(&mut line)?;
    assert!(line.starts_with("INFO Controller address learned."));
    assert!(line.contains("40s left"));
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    // The final control reply has no newline.
    let mut reply = [0; 4];
    reader.read_exact(&mut reply)?;
    assert_eq!(&reply, b"ERR ");
    Ok(())
}

#[test]
fn pairing_station_is_optional_and_never_claims_an_existing_entry() -> io::Result<()> {
    use nix::libc::{EEXIST, ENOSPC, EOPNOTSUPP};
    for (support, errno) in [
        (pairing::Support::Receiver, None),
        (pairing::Support::ApOnly, None),
        (pairing::Support::MonitorRetry, None),
        (pairing::Support::Station, Some(EEXIST)),
        (pairing::Support::Station, Some(EOPNOTSUPP)),
        (pairing::Support::Station, Some(ENOSPC)),
    ] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [support; 2];
        radio.io.station_error.set(errno);
        let t = Instant::now();
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        s.start_pairing(t)?;
        let mut request = packet(FIRST, 0x70, &[0x70, 1]);
        s.wifi_packet(&mut request, t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
        assert!(s.r.delivery.station.is_none());
        s.wifi_packet(&mut request, t + Duration::from_secs(1))?;
        assert_eq!(s.r.delivery.sent, 3);
        s.end_pairing(status::PairingFeedback::Cancelled)?;
        assert_eq!(
            *s.r.io.stations.borrow(),
            errno.map(|_| (FIRST, true)).as_slice()
        );
    }
    Ok(())
}

#[test]
fn pairing_station_stops_on_uncertain_ownership_or_failed_removal() -> io::Result<()> {
    use nix::libc::{EINTR, EIO, ENOBUFS, ENOENT, ETIMEDOUT};
    for error in [ETIMEDOUT, EINTR, ENOBUFS, ENOENT, EIO] {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let t = Instant::now();
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        s.start_pairing(t)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        let mut second = pairing_status(FIRST, 1, false);
        if matches!(error, ETIMEDOUT | EINTR | ENOBUFS) {
            s.r.io.station_error.set(Some(error));
            assert_eq!(
                s.wifi_packet(&mut second, t).unwrap_err().raw_os_error(),
                Some(error)
            );
            assert!(s.r.delivery.station.is_none());
            s.end_pairing(status::PairingFeedback::Cancelled)?;
            assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        } else {
            s.wifi_packet(&mut second, t)?;
            s.r.io.station_error.set(Some(error));
            let result = s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), t);
            if error == ENOENT {
                result?;
                assert_eq!(s.r.delivery.station, None);
                assert_eq!(s.clients.existing_slot(FIRST), Some(1));
            } else {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(error));
                assert_eq!(s.r.delivery.station, Some(FIRST));
                assert!(s.clients.existing_slot(FIRST).is_none());
            }
        }
        assert!(s.bonds.paired().is_empty());
    }
    Ok(())
}

#[test]
fn duplicate_pairing_status_cannot_spend_two_replies() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
    let now = Instant::now();
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1, 1]), now)?;
    let mut missed = pairing_status(FIRST, 3, false);
    s.wifi_packet(&mut missed, now)?;
    s.wifi_packet(&mut missed, now)?;
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.r.delivery.missed, 1);
    Ok(())
}

#[test]
fn pairing_retry_is_reserved_for_one_device_and_stops_on_delivery() -> io::Result<()> {
    for ack in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [pairing::Support::MonitorRetry; 2];
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
        s.wifi_packet(&mut request, now)?;
        let deadline = s.pair.until;
        assert_eq!(s.r.io.monitor_retries.get(), 0);
        s.wifi_packet(&mut pairing_status(SECOND, 1, false), now)?;
        assert_eq!(s.r.delivery.sent, 1);
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
        assert_eq!(s.r.io.monitor_retries.get(), 1);
        assert_eq!(s.r.io.frames.borrow()[0], s.r.io.frames.borrow()[1]);
        assert_eq!(*s.r.io.beacons.borrow(), [true, false, true]);
        assert!(!s.pair.accepts(now));
        assert!(!s.snapshot(now).pairing);
        assert_eq!(s.pair.candidate, Some(FIRST));
        for kind in [0x40, 0x70, 0] {
            s.wifi_packet(&mut packet(SECOND, kind, &[0x70, 1, 1, 0]), now)?;
        }
        assert_eq!(s.r.io.frames.borrow().len(), 2);
        assert!(!s.bonds.admits(SECOND, now));
        s.wifi_packet(&mut packet(FIRST, 0x40, &[]), now)?;
        assert_eq!(
            &s.r.io.frames.borrow()[2][24..],
            &wire::beacon_frame(AP, 36, true)[24..]
        );
        if ack {
            s.wifi_packet(&mut pairing_status(FIRST, 2, true), now)?;
        } else {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        }
        assert_eq!(*s.r.io.beacons.borrow(), [true, false, true, false]);
        s.wifi_packet(&mut pairing_status(FIRST, 3, false), now)?;
        s.wifi_packet(&mut request, now)?;
        assert_eq!(s.r.delivery.sent, 2);
        assert_eq!(s.pair.until, deadline);
        assert!(s.bonds.paired().is_empty());
        assert_eq!(s.snapshot(now).connected, 0);
    }
    Ok(())
}

#[test]
fn pairing_retry_expires_on_the_original_window_or_cancellation_with_another_player()
-> io::Result<()> {
    for stop in ["cancel", "suspend", "window", "retry timeout", "last reply"] {
        let mut radio = Wifi::new(AP, vec![6], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([SECOND]));
        connect(&mut s, 1, SECOND, 1)?;
        let now = Instant::now();
        s.start_pairing(now)?;
        if stop == "window" {
            s.pair.until = now + Duration::from_secs(1);
        }
        let original = s.pair.until;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        let invitation = s.pair.until;
        s.wifi_packet(&mut pairing_status(FIRST, 4, false), now)?;
        assert!(s.pair.retry_beacon.is_some_and(|b| b.until <= original));
        assert_eq!(s.r.io.monitor_retries.get(), 0);
        assert_eq!(s.r.delivery.sent, 2);
        match stop {
            "cancel" => s.adapter_command("pair --stop", now, Vec::new())?,
            "suspend" => s.prepare_sleep()?,
            "last reply" => {
                let mut retry = packet(FIRST, 0x0870, &[0x70, 1]);
                s.wifi_packet(&mut retry, now)?;
                assert_eq!(s.r.delivery.sent, 2);
                s.wifi_packet(&mut retry, now + Duration::from_secs(1))?;
                assert_eq!(s.r.delivery.sent, 3);
            }
            _ => {
                let time = original.min(now + Duration::from_secs(6));
                s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), time)?;
                s.expire_wifi(time)?;
                assert!(s.bonds.invited(FIRST, time));
                assert_eq!(s.pair.until, invitation);
                s.wifi_packet(&mut pairing_status(FIRST, 5, false), time)?;
            }
        }
        assert_eq!(s.pair.retry_beacon, None);
        assert_eq!(s.r.io.beacons.borrow().last(), Some(&false));
        assert!(s.clients.0[&1].input_ready());
        assert!(s.r.io.changes.borrow().is_empty());
        if matches!(stop, "cancel" | "suspend") {
            assert!(!s.bonds.invited(FIRST, now));
            s.wifi_packet(&mut pairing_status(FIRST, 5, false), now)?;
            assert_eq!(s.r.io.beacons.borrow().last(), Some(&false));
        }
    }
    Ok(())
}

#[test]
fn pairing_monitor_first_compares_one_fast_submission_then_ap_fallback() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::MonitorFirst; 2];
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    assert!(s.r.io.last_setup.get());
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), now)?;
    assert!(!s.r.io.last_setup.get());
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    assert_eq!(s.r.io.frames.borrow()[0], s.r.io.frames.borrow()[1]);
    Ok(())
}

#[test]
fn pairing_monitor_refusal_falls_back_and_missing_status_never_forces_retries() -> io::Result<()> {
    use pairing::Support::{ApOnly, MonitorRetry, Receiver};
    for (support, refusal) in [
        (Receiver, None),
        (MonitorRetry, Some(nix::libc::EOPNOTSUPP)),
        (MonitorRetry, Some(nix::libc::EAGAIN)),
        (MonitorRetry, None),
    ] {
        let mut radio = Wifi::new(AP, vec![36, 1], Recording::default());
        radio.pairing_support = [support; 2];
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        if support == MonitorRetry && refusal.is_none() {
            s.expire_wifi(now + Duration::from_secs(12))?;
            assert_eq!(s.r.io.monitor_retries.get(), 0);
            assert_eq!(s.r.delivery.sent, 1);
            assert!(s.bonds.invited(FIRST, now));
            continue;
        }
        s.r.io.error.set(refusal);
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
        if support == Receiver {
            assert_eq!(s.r.io.monitor_retries.get(), 0);
            assert_eq!(*s.r.io.beacons.borrow(), [true, false]);
        } else if refusal == Some(nix::libc::EAGAIN) {
            assert_eq!(s.r.delivery.sent, 1);
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
            assert_eq!(s.r.io.monitor_retries.get(), 2);
            assert_eq!(s.r.pairing_support(), MonitorRetry);
        } else {
            assert_eq!(s.r.io.monitor_retries.get(), 1);
            assert_eq!(s.r.pairing_support(), ApOnly);
            s.end_pairing(status::PairingFeedback::Cancelled)?;
            s.r.next_channel(false)?;
            assert_eq!(s.r.pairing_support(), MonitorRetry);
            s.r.restore_preferred_channel()?;
            assert_eq!(s.r.pairing_support(), ApOnly);
        }
        assert_eq!(s.r.delivery.sent, 2);
        assert_eq!(s.r.io.frames.borrow().len(), 2);
    }
    Ok(())
}

#[test]
fn pairing_retry_preserves_the_observed_late_association_without_inventing_an_ack() -> io::Result<()>
{
    // MT7922, shared channel 161. The pad knew our address, but Xax
    // had no saved entry for it. Replay host observations without sleeps.
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::MonitorRetry; 2];
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([SECOND]));
    s.start_pairing(start)?;
    let request = |seq: u16| {
        let mut frame = packet(FIRST, 0x70, &[0x70, 1]);
        frame[30..32].copy_from_slice(&(seq << 4).to_le_bytes());
        frame
    };
    s.wifi_packet(&mut request(7), start)?;
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), at(11))?;
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), at(22))?;
    s.expire_wifi(at(6_000))?;
    assert!(s.pair.retry_beacon.is_none());
    s.wifi_packet(&mut request(8), at(16_235))?;
    s.wifi_packet(&mut pairing_status(FIRST, 2, false), at(16_245))?;
    assert_eq!(s.r.delivery.missed, 3);
    s.expire_wifi(at(18_636))?;
    assert!(s.bonds.invited(FIRST, at(18_636)));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), at(18_636))?;
    assert!(!s.r.delivery.acknowledged);
    assert_eq!(s.r.peers[&1].mac, FIRST);
    assert!(s.bonds.credential(FIRST).is_none());
    assert!(s.bonds.credential(SECOND).is_some());
    assert_eq!(s.snapshot(at(18_636)).connected, 0);
    Ok(())
}

#[test]
fn explicit_delivery_failures_are_bounded_and_late_association_wins() -> io::Result<()> {
    for late in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
        s.start_pairing(Instant::now())?;
        let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
        s.wifi_packet(&mut request, Instant::now())?;
        for seq in [4095, 4095, 0] {
            s.wifi_packet(&mut pairing_status(FIRST, seq, false), Instant::now())?;
        }
        // Even if the controller was already off channel for the first
        // exchange, the next request still gets a reply.
        assert_eq!(s.r.io.frames.borrow().len(), 2);
        let repeat = Instant::now() + Duration::from_millis(100);
        assert!(!s.expire_wifi(repeat)?);
        assert_eq!(s.pair.candidate, Some(FIRST));
        s.wifi_packet(&mut request, repeat)?;
        for _ in 0..3 {
            s.wifi_packet(&mut pairing_status(FIRST, 1, false), repeat)?;
        }
        s.wifi_packet(&mut request, repeat)?;
        assert_eq!(s.r.io.frames.borrow().len(), 3);
        // Real controller associations have followed pairing by up to
        // 2.87 seconds. A negative TX report alone must not reject these.
        let waiting = repeat + Duration::from_millis(2800);
        assert!(!s.expire_wifi(waiting)?);
        assert_eq!(s.pair.candidate, Some(FIRST));
        if late {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), waiting)?;
            // Losing the first association must not resume retries or
            // cancel the original invitation.
            s.wifi_packet(&mut packet(FIRST, 0xa0, &[1, 0]), waiting)?;
            assert!(s.r.peers.is_empty());
        }
        let after_grace = repeat + Duration::from_secs(6);
        assert!(!s.expire_wifi(after_grace)?);
        assert_eq!(s.pair.candidate.is_some(), late);
        if late {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), after_grace)?;
            assert_eq!(s.r.peers[&1].mac, FIRST);
        }
        assert_eq!(
            matches!(s.pair.feedback, Some(status::PairingFeedback::Failed)),
            !late
        );
    }
    Ok(())
}

#[test]
fn lost_association_reply_can_be_repeated_without_restarting_setup() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let link = s.clients.0[&1].link;
    let seen = s.r.peers[&1].last_seen;
    let mut retry = packet(FIRST, 0x0800, &[0; 14]);
    let later = now + Duration::from_millis(50);
    s.wifi_packet(&mut retry, later)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    assert_eq!(&s.r.io.frames.borrow()[1][24..], wire::ASSOC_RESPONSE);
    assert_eq!(s.clients.0[&1].last_association, now);
    assert!(s.clients.0[&1].link == link);
    assert_eq!(s.r.peers[&1].last_seen, seen);

    // After Hello, an early duplicate must not reset Identify or take
    // a wake from this pad.
    let hello = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), later)?;
    let sent = s.r.io.frames.borrow().len();
    s.wifi_packet(&mut retry, later)?;
    assert_eq!(s.r.io.frames.borrow().len(), sent);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    Ok(())
}

#[test]
fn setup_diagnostics_track_only_the_current_association() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.io.generic_card = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert!(s.r.peers[&1].setup_stage().contains("association reply"));
    poll(&mut s, FIRST)?;
    assert!(s.r.peers[&1].setup_stage().contains("QoS polls"));
    s.wifi_packet(&mut packet(FIRST, 0x1188, &[]), Instant::now())?;
    assert_eq!(s.r.peers[&1].setup_stage(), "received setup data");
    s.wifi_packet(&mut packet(FIRST, 0xa0, &[]), Instant::now())?;
    assert!(s.r.peers.is_empty());
    identify(&mut s, 1, FIRST, 1)?;
    assert_eq!(s.r.peers[&1].setup_stage(), "installed link key");
    Ok(())
}

#[test]
fn silent_association_releases_only_that_slot_before_authentication() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
    connect(&mut s, 1, FIRST, 1)?;
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
    let at = s.r.peers[&2].last_seen + Duration::from_secs(4);
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
    assert!(!s.expire_wifi(at - Duration::from_millis(1))?);
    assert!(s.r.peers.contains_key(&2));
    assert!(!s.expire_wifi(at)?);
    assert!(!s.r.peers.contains_key(&2));
    assert!(s.clients.0[&1].connected());
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[4..10], SECOND);
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), at)?;
    assert_eq!(s.r.peers[&2].mac, SECOND);
    Ok(())
}

#[test]
fn receiver_light_tracks_pairing_and_the_last_connected_pad() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    assert!(radio.indicator.is_none());
    let indicator = Arc::new(AtomicU8::new(2));
    radio.indicator = Some(indicator.clone());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let light = || indicator.load(Ordering::Relaxed);
    assert_eq!(light(), 2);
    s.handle(Some(Event::Button), Instant::now())?;
    assert_eq!(light(), 0);
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert_eq!(light(), 2);
    connect(&mut s, 1, FIRST, 1)?;
    assert_eq!(light(), 1);
    s.start_pairing(Instant::now())?;
    assert_eq!(light(), 0);
    connect(&mut s, 2, SECOND, 2)?;
    assert_eq!(light(), 0);
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert_eq!(light(), 1);
    s.remove(1, "power off")?;
    assert_eq!(light(), 1);
    s.remove(2, "power off")?;
    assert_eq!(light(), 2);
    Ok(())
}

#[test]
fn two_players_replay_rejection_silent_loss_and_reconnection() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let view = s.snapshot(Instant::now());
    assert_eq!(view.connected, 2);
    assert!(view.transport == Some(status::Transport::Wifi));
    assert_eq!(view.channel, Some(36));
    assert!(view.usb.is_none());
    let press = gip::packet(7, SYSTEM, 4, &[1, 0x5b]);
    let release = gip::packet(7, SYSTEM, 5, &[0, 0x5b]);
    let old = encrypted(FIRST, 1, 3, &press);
    let mut tampered = encrypted(FIRST, 1, 5, &press);
    *tampered.last_mut().unwrap() ^= 1;
    for mut frame in [
        old.clone(),
        encrypted(FIRST, 1, 4, &release),
        old.clone(),
        tampered,
        encrypted(FIRST, 2, 6, &press),
        packet(FIRST, 0x1188, &press),
        packet(FIRST, 0xa0, &[1, 0]),
        packet(FIRST, 0, &[0; 14]),
    ] {
        s.wifi_packet(&mut frame, Instant::now())?;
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
    let guide = events
        .iter()
        .filter(|e| e.code() == evdev::KeyCode::BTN_MODE.0)
        .map(|e| e.value())
        .collect::<Vec<_>>();
    assert_eq!(guide, [1, 0]);
    assert_eq!(s.clients.0[&1].counters.unwrap()[0], 4);
    assert_eq!(s.clients.0[&2].counters.unwrap()[0], 2);

    let later = Instant::now() + Duration::from_secs(3);
    let sent = s.r.io.frames.borrow().len();
    let polls = s.r.peers[&2].polls;
    s.wifi_packet(&mut packet(SECOND, 0x11c8, &[0, 0]), later)?;
    assert_eq!(s.r.peers[&2].polls, polls + 1);
    assert_eq!(s.r.io.frames.borrow().len(), sent + 1);
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[..2], &[0xc8, 2]);
    s.wifi_packet(&mut old.clone(), later)?;
    // Losing one player while the other still polls is not a radio stall.
    assert!(!s.expire_wifi(later)?);
    assert_eq!(s.r.peers.len(), 1);
    assert_eq!(s.r.peers[&2].mac, SECOND);
    connect(&mut s, 1, FIRST, 3)?;
    s.wifi_packet(&mut old.clone(), Instant::now())?;
    assert_eq!(s.clients.0[&1].counters.unwrap()[0], 2);
    Ok(())
}

#[test]
fn reconnect_matches_dongle_sequence_and_prioritizes_identify() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let mut assoc = packet(FIRST, 0, &[0x10, 0x0f, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    s.wifi_packet(&mut assoc, Instant::now())?;
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[7, 0]), Instant::now())?;
    s.wifi_packet(&mut packet(FIRST, 0x40, &[0; 12]), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    for _ in 0..63 {
        poll(&mut s, FIRST)?;
    }
    let identity = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &identity), Instant::now())?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[..2], &[0xc8, 2]);
    poll(&mut s, FIRST)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(frames.len(), 66);
    for (i, frame) in frames[1..65].iter().enumerate() {
        assert_eq!(&frame[..2], &[0xc8, 2]);
        assert_eq!(u16::from_le_bytes([frame[22], frame[23]]) >> 4, i as u16);
        assert_eq!(&frame[24..], [0, 0]);
    }
    let identify = frames.last().unwrap();
    assert_eq!(&identify[..4], [0x88, 2, 160, 0]);
    assert_eq!(&identify[4..10], FIRST);
    assert_eq!(&identify[10..16], AP);
    assert_eq!(&identify[16..22], AP);
    assert_eq!(&identify[22..], [0, 4, 6, 0, 4, 0x20, 1, 0]);
    Ok(())
}

#[test]
fn repeated_radio_frame_cannot_advance_setup_or_drain_the_next_command() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let mut frame = packet(FIRST, 0x1188, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]));
    frame[8 + 24] = 1;
    s.wifi_packet(&mut frame, now)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    frame[8 + 1] |= 8; // same MPDU, radio retry flag
    s.wifi_packet(&mut frame, now)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    assert_eq!(s.clients.0[&1].wireless(now).packets, 1);
    poll(&mut s, FIRST)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [4, SYSTEM, 1, 0]
    );
    // A retry can be the first copy received on a different TID or sequence.
    frame[8 + 24] = 2;
    s.wifi_packet(&mut frame, now)?;
    frame[8 + 22] = 16;
    s.wifi_packet(&mut frame, now)?;
    assert_eq!(s.clients.0[&1].wireless(now).packets, 3);
    Ok(())
}

#[test]
fn original_pad_can_signal_start_without_exposing_plaintext_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let report = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    for message in [
        hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]),
        gip::packet(4, SYSTEM, 1, &metadata::gamepad_example((1, 1), 14, false)),
    ] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &message), Instant::now())?;
        drain(&mut s, 1)?;
    }
    assert!(s.clients.0[&1].endpoints[&0].start_request.is_some());
    for wrong in [
        gip::packet(0x20, 1, 1, &[0; 14]),
        gip::packet(0x20, SYSTEM, 1, &[0; 14]),
        gip::packet(0x20, 0, 1, &[0; 13]),
        report[..17].to_vec(),
    ] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &wrong), Instant::now())?;
    }
    assert!(s.clients.0[&1].endpoints[&0].security.is_none());
    for message in [&report, &report, &gip::packet(3, SYSTEM, 4, &[0x80])] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, message), Instant::now())?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.security.is_some() && ep.start_request.is_none());
        assert!(ep.pad.is_none() && s.r.peers[&1].key.is_none());
        assert_eq!(ep.security_sequence, 1);
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 0);
        assert_eq!(view.devices[0].wireless.as_ref().unwrap().input_reports, 0);
    }
    drain(&mut s, 1)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f.get(26..), Some([5, SYSTEM, _, 1, 1])))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn setup_ack_uses_the_requesting_wake_even_when_the_next_poll_is_lost() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let request = gip::packet(6, SYSTEM | 0x10, 4, &[0, 0xc1, 0, 1, 0, 0]);
    let mut frame = packet(FIRST, 0x1188, &request);
    s.wifi_packet(&mut frame, Instant::now())?;
    let ack = [1, SYSTEM, 4, 9, 0, 6, SYSTEM, 6, 0, 0, 0, 0, 0];
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], ack);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    // A busy packet socket keeps the ACK at the head for the next poll.
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut frame, Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    poll(&mut s, FIRST)?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], ack);
    Ok(())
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

#[test]
fn missed_encryption_reply_retries_once_without_restarting_discovery() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    let associated = s.clients.0[&1].last_association;
    let pending = |peer: &Peer| {
        peer.pending
            .borrow()
            .iter()
            .map(|c| c.frame.clone())
            .collect::<Vec<_>>()
    };
    let queued = pending(&s.r.peers[&1]);
    let sequence = s.r.peers[&1].sequence.get();
    s.r.io.frames.borrow_mut().clear();

    // The radio reports the miss after Xax has switched to protected Identify.
    let mut missed = encryption_status(FIRST, false);
    s.wifi_packet(&mut missed, associated - Duration::from_millis(1))?;
    assert!(s.r.io.frames.borrow().is_empty());
    for _ in 0..3 {
        s.wifi_packet(&mut missed, Instant::now())?;
    }
    assert_eq!(
        *s.r.io.frames.borrow(),
        [wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM)]
    );
    assert_eq!(pending(&s.r.peers[&1]), queued);
    assert_eq!(s.r.peers[&1].sequence.get(), sequence);
    assert!(s.clients.0[&1].awaiting_metadata());
    assert!(!s.clients.0[&1].input_ready());

    drain(&mut s, 1)?;
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &identify), Instant::now())?;
    drain(&mut s, 1)?;
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &input), Instant::now())?;
    assert!(s.clients.0[&1].input_ready());
    assert_eq!(s.clients.0[&1].last_association, associated);
    Ok(())
}

#[test]
fn missed_encryption_reply_is_isolated_to_the_starting_controller() -> io::Result<()> {
    for (product, firmware, length) in [
        (0x02d1, [1, 1, 279, 2], 14),
        (0x02d1, [1, 1, 279, 3], 14),
        (0x02dd, [1, 1, 279, 2], 14),
        (0x02e3, [2, 3, 0, 0], 29),
        // Standard gamepad descriptor under the Adaptive Controller ID.
        (0x0b0a, [1, 0, 0, 0], 14),
    ] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 7)?;
        let identity = hello(0, 0x045e, product, firmware);
        let blob = metadata::gamepad_example((firmware[0], firmware[1]), length, false);
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 2, SECOND, 9, &identity, &identify)?;
        miss_then_ack(&mut s, SECOND)?;
        let other_input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 7, 3, &other_input), Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
        drain(&mut s, 2)?;
        s.wifi_packet(&mut encrypted(SECOND, 9, 1, &identify), Instant::now())?;
        drain(&mut s, 2)?;
        let input = gip::packet(0x20, 0, 1, &vec![0; usize::from(length)]);
        s.wifi_packet(&mut encrypted(SECOND, 9, 2, &input), Instant::now())?;
        assert_eq!(s.snapshot(Instant::now()).connected, 2);
    }
    Ok(())
}

#[test]
fn missed_encryption_reply_preserves_class_configuration_and_input() -> io::Result<()> {
    // Model each class as a primary controller with an installed key.
    for (class, size, extra, response, config) in [
        (
            "Windows.Xbox.Input.NavigationController",
            2,
            &[][..],
            0,
            &[][..],
        ),
        (
            "Microsoft.Xbox.Input.Wheel",
            17,
            &[(10, 3, 8), (0x21, 11, 16)],
            0x21,
            &[12, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            "Microsoft.Xbox.Input.FlightStick",
            43,
            &[(0, 4, 0x20)],
            0,
            &[6, 4, 2, 9],
        ),
        (
            "Microsoft.Xbox.Input.ArcadeStick",
            22,
            &[(10, 3, 8), (0x21, 4, 16)],
            0x21,
            &[16, 0, 0, 12],
        ),
    ] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let identity = hello(0, 0xfade, 0x24, [1, 0, 4, 2]);
        let messages = [&[(0x20, size, 16)][..], extra].concat();
        let blob = metadata::class_example(class, &[], &[], &messages);
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 1, FIRST, 9, &identity, &identify)?;
        miss_then_ack(&mut s, FIRST)?;
        drain(&mut s, 1)?;
        s.wifi_packet(&mut encrypted(FIRST, 9, 1, &identify), Instant::now())?;
        if !config.is_empty() {
            assert!(s.clients.0[&1].endpoints[&0].config.is_some());
            drain(&mut s, 1)?;
            let setup = gip::packet(response, 0, 3, config);
            s.wifi_packet(&mut encrypted(FIRST, 9, 2, &setup), Instant::now())?;
        }
        drain(&mut s, 1)?;
        let input = gip::packet(0x20, 0, 4, &vec![0; usize::from(size)]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 3, &input), Instant::now())?;
        assert!(s.clients.0[&1].endpoints[&0].input_seen, "{class}");
    }
    Ok(())
}

#[test]
fn only_submitted_duplicate_confirmations_supersede_the_original_reply() -> io::Result<()> {
    for rejected in [false, true] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        s.r.io.frames.borrow_mut().clear();
        s.r.io.error.set(rejected.then_some(nix::libc::EBUSY));
        s.wifi_packet(
            &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
            Instant::now(),
        )?;
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(!rejected));
        s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
        assert_eq!(
            *s.r.io.frames.borrow(),
            [wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM)]
        );
    }
    Ok(())
}

#[test]
fn rejected_encryption_retry_waits_for_a_new_controller_request() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    s.r.io.frames.borrow_mut().clear();
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
    assert!(s.r.io.error.get().is_none());
    s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(
        &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
        Instant::now(),
    )?;
    s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    Ok(())
}

#[test]
fn ack_or_protected_traffic_suppresses_late_encryption_failures() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    begin_protected_discovery(&mut s, 2, SECOND, 7)?;
    s.wifi_packet(&mut encryption_status(FIRST, true), Instant::now())?;
    // Even a partial protected Identify proves the controller switched.
    let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
    s.wifi_packet(&mut encrypted(SECOND, 7, 1, &chunk), Instant::now())?;
    assert!(s.clients.0[&2].awaiting_metadata());
    s.r.io.frames.borrow_mut().clear();
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut encryption_status(mac, false), Instant::now())?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    Ok(())
}

#[test]
fn protected_status_preserves_identify_and_metadata_uses_the_same_wake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    poll(&mut s, FIRST)?; // Pause
    poll(&mut s, FIRST)?; // Identify
    let open_last = |s: &Session<Wifi<Recording>>| {
        let mut frame = s.r.io.frames.borrow().last().unwrap().clone();
        assert_eq!(&frame[..2], &[0x88, 0x42]);
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        let key = ccmp::Key::new(&[9; 16], 1).unwrap();
        let (pn, data) = key.open(header, body).unwrap();
        (pn.value, data.to_vec())
    };
    let (pn, identify) = open_last(&s);
    assert_eq!(&identify[..2], &[4, SYSTEM]);
    let mut battery = gip::packet(3, SYSTEM, 4, &[0x80, 0, 0, 0]);
    // Two bytes cannot begin a one-byte transfer. Keep Identify queued
    // when reassembly will reject the apparent first fragment.
    battery.extend([4, 0xf0, 5, 2, 1, 1, 2]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &battery), Instant::now())?;
    assert_eq!(open_last(&s), (pn + 1, identify));

    // The first fragment of a 186-byte metadata message requests an ACK.
    let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &chunk), Instant::now())?;
    let ack = vec![1, SYSTEM, 5, 9, 0, 4, SYSTEM, 2, 0, 0, 0, 184, 0];
    assert_eq!(open_last(&s), (pn + 2, ack));
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert!(s.clients.0[&1].awaiting_metadata());
    Ok(())
}

#[test]
fn delayed_protected_metadata_supersedes_queued_discovery_before_ack() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    poll(&mut s, FIRST)?; // Pause
    poll(&mut s, FIRST)?; // Identify
    // The request timer fires without any further polls. Then the initial
    // response finally arrives and grants one window for its fragment ACK.
    for seq in [5, 8, 11] {
        for request in [
            gip::packet(5, SYSTEM, seq, &[1]),
            gip::packet(5, SYSTEM, seq + 1, &[0]),
            gip::packet(4, SYSTEM, seq + 2, &[]),
        ] {
            s.r.gip(1, FIRST, true, &request)?;
        }
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 4);
    }
    let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &chunk), Instant::now())?;
    let mut frame = s.r.io.frames.borrow().last().unwrap().clone();
    let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
    let (_, data) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
    assert_eq!(data, [1, SYSTEM, 5, 9, 0, 4, SYSTEM, 2, 0, 0, 0, 184, 0]);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn protected_metadata_acks_follow_progress_in_the_same_wake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    let mut tx = gip::Reliable::start(4, SYSTEM, 5, metadata::SAMPLE.to_vec(), Instant::now())?;
    let key = ccmp::Key::new(&[9; 16], 1)?;
    for pn in 1..=4 {
        // Only the middle two fragments explicitly request an ACK. The
        // first follows a status message in the same encrypted payload.
        let mut fragment = tx.packet().to_vec();
        if pn == 1 || pn == 4 {
            fragment[1] &= !0x10;
        }
        let mut bytes = if pn == 1 {
            gip::packet(3, SYSTEM, 4, &[0x80])
        } else {
            Vec::new()
        };
        bytes.extend(fragment);
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &bytes), Instant::now())?;
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        let mut sent = s.r.io.frames.borrow().last().unwrap().clone();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        let (_, data) = key.open(header, body).unwrap();
        let ack = tx.acknowledge(data[2], &data[4..], Instant::now());
        assert_eq!(
            ack,
            if pn == 4 {
                gip::TxAck::CompleteFragment
            } else {
                gip::TxAck::Send
            }
        );
    }
    s.wifi_packet(&mut encrypted(FIRST, 9, 5, tx.packet()), Instant::now())?;
    drain(&mut s, 1)?;
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 6, &input), Instant::now())?;
    assert!(s.clients.0[&1].connected());
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
    Ok(())
}

#[test]
fn initial_identify_retry_replaces_only_the_previous_unsent_request() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), Instant::now())?;
    poll(&mut s, FIRST)?;
    // The pad stops polling while the first request's duplicate is queued.
    for sequence in 2..=4 {
        s.r.gip(1, FIRST, false, &[4, SYSTEM, sequence, 0])?;
    }
    poll(&mut s, FIRST)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [4, SYSTEM, 4, 0]
    );
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    Ok(())
}

#[test]
fn a_restarted_transfer_acknowledges_the_new_sequence_in_its_own_wake() -> io::Result<()> {
    for command in [4, 6] {
        let mut radio = Wifi::new(AP, vec![11], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        let fragment = |seq| packet(FIRST, 0x1188, &[command, 0xf0, seq, 2, 0xba, 1, 1, 2]);
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.wifi_packet(&mut fragment(5), Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        s.wifi_packet(&mut fragment(6), Instant::now())?;
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[26..],
            [1, SYSTEM, 6, 9, 0, command, SYSTEM, 2, 0, 0, 0, 184, 0]
        );
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn setup_preserves_a_complete_ack_and_retires_superseded_partial_acks() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let complete = gip::packet(6, SYSTEM | 0x10, 3, &[0, 0xc1, 0, 1, 0, 0]);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut packet(FIRST, 0x1188, &complete), Instant::now())?;
    // Two transfers begin within one wake. Only the last can make progress.
    let mut data = Vec::new();
    for seq in [4, 5] {
        data.extend([6, 0xf0, seq, 2, 4, 1, 2]);
    }
    s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [1, SYSTEM, 3, 9, 0, 6, SYSTEM, 6, 0, 0, 0, 0, 0]
    );
    poll(&mut s, FIRST)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [1, SYSTEM, 5, 9, 0, 6, SYSTEM, 2, 0, 0, 0, 2, 0]
    );
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn stalled_setup_sends_only_the_latest_cumulative_ack() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    drain(&mut s, 1)?;
    let first = [4, 0xf0, 5, 2, 4, 1, 2];
    for pn in 1..=20 {
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &first), Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    }
    let last = [4, 0xb0, 5, 2, 2, 3, 4];
    s.wifi_packet(&mut encrypted(FIRST, 9, 21, &last), Instant::now())?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    let mut sent = s.r.io.frames.borrow().last().unwrap().clone();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    let (_, data) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
    assert_eq!(data, [1, SYSTEM, 5, 9, 0, 4, SYSTEM, 4, 0, 0, 0, 0, 0]);
    Ok(())
}

#[test]
fn security_ack_delivers_the_next_fragment_without_an_extra_poll() -> io::Result<()> {
    use crate::security::tests::client_data;

    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let (_, certificate, _) = crate::trust::tests::v1_device(crate::trust::Issuer::Unknown)?;
    begin_security(&mut s, 1, FIRST)?;
    let device_ack = |sequence| gip::packet(6, 0x30, sequence, &[0, 0xc1, 0, 1, 0, 0]);
    for data in [
        device_ack(1),
        gip::packet(6, 0x30, 2, &client_data(2, 1, &[7; 80])),
        gip::packet(6, 0x30, 3, &client_data(3, 1, &certificate)),
    ] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
        drain(&mut s, 1)?;
        let ep = &s.clients.0[&1].endpoints[&0];
        if ep.security_sequence < 4 {
            // A GET can have a large fragmented response, even after the
            // controller acknowledges the short request.
            let deadline = ep.auth_deadline;
            let ack = gip::packet(
                1,
                SYSTEM,
                ep.security_sequence,
                &[0, 6, SYSTEM, 14, 0, 0, 0, 14, 0],
            );
            s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
            assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
        }
    }
    // Original 045e:02d1 host key transfer. The last ACK has a nonzero
    // receive window even though all 274 bytes have been acknowledged.
    let initial = s.clients.0[&1].endpoints[&0].auth_deadline;
    for (offset, window) in [(58u16, 227), (116, 169), (174, 111), (232, 53), (274, 11)] {
        let [lo, hi] = offset.to_le_bytes();
        let ack = gip::packet(1, SYSTEM, 4, &[0, 6, SYSTEM, lo, hi, 0, 0, window, 0]);
        let at = Instant::now();
        s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), at)?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.auth_deadline, initial);
        let expected = ep.tx.as_ref().unwrap().packet();
        assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], expected);
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    let tx = ep.tx.as_mut().unwrap();
    assert_eq!(tx.progress(), (274, 274));
    assert!(
        gip::Frame::decode(tx.packet())
            .unwrap()
            .0
            .payload
            .is_empty()
    );
    // The real pad took another 650 ms to acknowledge the key. Do not
    // duplicate the completed transfer or infer authentication from the ACK.
    assert!(matches!(
        tx.tick(tx.last_sent() + Duration::from_millis(650)),
        gip::Retry::Wait
    ));
    assert!(s.r.peers[&1].key.is_none());
    let deadline = ep.auth_deadline;
    // A repeated final ACK asks for the terminator again. If the socket
    // is busy, the actual device ACK must cancel that queued copy.
    let ack = gip::packet(1, SYSTEM, 4, &[0, 6, SYSTEM, 18, 1, 0, 0, 11, 0]);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &device_ack(4)), Instant::now())?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..30],
        [1, SYSTEM, 4, 9]
    );
    drain(&mut s, 1)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..30],
        [6, 0x30, 5, 50]
    );
    // All SET acknowledgments look identical. Neither a repeated key
    // ACK nor a delayed Hello ACK can acknowledge the host Finished.
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    for previous in [4, 1] {
        s.wifi_packet(
            &mut packet(FIRST, 0x1188, &device_ack(previous)),
            Instant::now(),
        )?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.security_sequence, 5, "late ACK {previous}");
        assert_eq!(ep.auth_deadline, deadline);
        assert_eq!(
            ep.security.as_ref().unwrap().waiting_for(),
            "host Finished acknowledgment"
        );
    }
    s.wifi_packet(&mut packet(FIRST, 0x1188, &device_ack(5)), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.security_sequence, 6);
    assert_eq!(
        ep.security.as_ref().unwrap().waiting_for(),
        "device Finished"
    );
    assert!(s.r.peers[&1].key.is_none());
    Ok(())
}

#[test]
fn late_security_ack_retires_only_the_acknowledged_retry() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), Instant::now())?;
    drain(&mut s, 1)?;
    let tx = gip::Reliable::start(6, SYSTEM, 5, vec![1; 90], Instant::now())?;
    let first = tx.packet().to_vec();
    let ack = |sequence, offset, window| {
        gip::packet(
            1,
            SYSTEM,
            sequence,
            &[0, 6, SYSTEM, offset, 0, 0, 0, window, 0],
        )
    };
    let mut expected = vec![6, 0xb0, 5, 0xa0, 0, 58];
    expected.extend([1; 32]);
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .tx = Some(tx);
    // A retry is queued after the first transmission but before a late ACK.
    for reply in [ack(4, 58, 32), ack(5, 59, 32)] {
        s.r.gip(1, FIRST, false, &first)?;
        s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
        assert_eq!(s.r.io.frames.borrow().last().unwrap()[26..], first);
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    // A zero receive window acknowledges the retry and pauses the next fragment.
    s.r.gip(1, FIRST, false, &first)?;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(5, 58, 0)), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(5, 58, 32)), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[26..], expected);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn delayed_poll_cannot_collect_multiple_copies_of_one_security_fragment() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.associate(1, FIRST)?;
    let fragment = gip::packet(6, SYSTEM | 0x10, 5, &[0; 50]);
    let next = gip::packet(6, SYSTEM | 0x10, 6, &[1; 14]);
    for _ in 0..MAX_PENDING + 1 {
        radio.gip(1, FIRST, false, &fragment)?;
    }
    radio.gip(1, FIRST, false, &next)?;
    let peer = radio.peers.get_mut(&1).unwrap();
    assert!(!peer.stalled.get());
    assert_eq!(peer.pending.borrow().len(), 2);
    for message in [&fragment, &next] {
        peer.respond(&radio.io, Instant::now())?;
        assert_eq!(&radio.io.frames.borrow().last().unwrap()[26..], message);
    }
    // A genuine GIP retry after transmission still goes through.
    radio.gip(1, FIRST, false, &fragment)?;
    assert_eq!(radio.peers[&1].pending.borrow().len(), 1);
    Ok(())
}

#[test]
fn reassociation_preserves_live_key_replay_state_and_timeout() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    let seen = s.r.peers[&1].last_seen;
    let request = seen + Duration::from_millis(180);
    s.r.io.frames.borrow_mut().clear();
    // A saved address alone cannot initiate or replace a session this way.
    for mut bad in [
        packet(SECOND, 0x20, &[0; 14]),
        packet(FIRST, 0x20, &[0; 9]),
        packet(FIRST, 0x4020, &[0; 14]),
    ] {
        s.wifi_packet(&mut bad, request)?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0x40, &[0; 12]), request)?;
    s.wifi_packet(&mut packet(FIRST, 0x20, &[0; 14]), request)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    assert_eq!(s.r.io.frames.borrow()[0][0], 0x50);
    assert_eq!(
        s.r.io.frames.borrow()[1],
        wire::frame(0x30, AP, FIRST, &wire::ASSOC_RESPONSE)
    );
    assert_eq!(s.r.peers[&1].last_seen, seen);
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    for pn in [2, 3] {
        s.wifi_packet(&mut encrypted(FIRST, 1, pn, &input), request)?;
    }
    let wireless = s.clients.0[&1].wireless(request);
    assert_eq!(wireless.input_reports, 2);
    assert!(wireless.history.recent_disconnects.is_empty());
    s.wifi_packet(
        &mut packet(FIRST, 0x20, &[0; 14]),
        request + Duration::from_secs(1),
    )?;
    assert!(s.expire_wifi(request + Duration::from_secs(2))?);
    assert!(s.r.peers.is_empty());
    Ok(())
}

#[test]
fn repeated_poll_does_not_consume_the_next_command_or_extend_the_link() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let mut request = packet(FIRST, 0x11c8, &[1, 0]);
    s.wifi_packet(&mut request, now)?;
    let cmd = gip::packet(5, SYSTEM, 2, &[0]);
    s.r.gip(1, FIRST, false, &cmd)?;
    request[9] |= 8;
    s.wifi_packet(&mut request, now + Duration::from_micros(200))?;
    let station = &s.r.peers[&1];
    assert_eq!(station.pending.borrow().len(), 1);
    assert_eq!(station.last_seen, now);
    assert_eq!(station.polls, 1);
    // A retry with a new sequence can be the first copy we heard.
    request[8 + 22] = 16;
    s.wifi_packet(&mut request, now + Duration::from_millis(8))?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], cmd);
    Ok(())
}

#[test]
fn acknowledged_identify_yields_the_next_wake_only_for_matching_status() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let cmd = gip::packet(4, SYSTEM, 1, &[]);
    s.r.gip(1, FIRST, false, &cmd)?;
    poll(&mut s, FIRST)?;
    let mut status = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
    status.extend_from_slice(s.r.io.frames.borrow().last().unwrap());
    // A rejected retry never went on air. Its sequence must not claim
    // the original's acknowledgment or invalidate it when it arrives.
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    poll(&mut s, FIRST)?;
    let mut stale = status.clone();
    stale[11 + 22] = 16;
    s.wifi_packet(&mut stale, Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.wifi_packet(&mut status, Instant::now())?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(())
}

#[test]
fn identify_gets_one_extra_poll_and_fresh_sequence_only_for_that_peer() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0, &[0; 14]), Instant::now())?;
    }
    let command = gip::packet(4, SYSTEM, 1, &[]);
    s.r.io.frames.borrow_mut().clear();
    s.r.gip(1, FIRST, false, &command)?;
    poll(&mut s, FIRST)?;
    poll(&mut s, SECOND)?;
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    let sent = s.r.io.frames.borrow();
    assert_eq!(sent.len(), 4);
    for i in [0, 2] {
        assert_eq!(&sent[i][4..10], FIRST);
        assert_eq!(&sent[i][24..26], [6, 0]);
        assert_eq!(&sent[i][26..], command);
    }
    assert_eq!(&sent[0][22..24], [0, 0]);
    assert_eq!(&sent[2][22..24], [16, 0]);
    assert_eq!(&sent[1][4..10], SECOND);
    assert_eq!((sent[1][0], sent[3][0]), (0xc8, 0xc8));
    Ok(())
}

#[test]
fn setup_retry_stops_on_metadata_or_confirmation_and_never_replays_outputs() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    s.r.gip(1, FIRST, false, &[4, SYSTEM, 1, 0])?;
    poll(&mut s, FIRST)?;
    let mut reply = gip::packet(3, SYSTEM, 1, &[0x80, 0, 0, 0]);
    reply.extend(gip::packet(4, SYSTEM, 2, &[0; 8]));
    s.r.received(1, Instant::now(), &reply)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    for command in [
        gip::packet(5, SYSTEM, 2, &[4]), // power off
        gip::packet(5, SYSTEM, 2, &[0]), // START
        super::super::security_complete(0, 3),
        gip::packet(4, SYSTEM | 1, 4, &[]), // accessory
    ] {
        s.r.gip(1, FIRST, false, &command)?;
        poll(&mut s, FIRST)?;
        poll(&mut s, FIRST)?;
        assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    }
    s.r.gip(1, FIRST, false, &[4, SYSTEM, 5, 0])?;
    s.r.install_key(1, &[9; 16], 1)?;
    poll(&mut s, FIRST)?;
    s.r.enable_encryption(1, FIRST)?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    s.r.gip(1, FIRST, true, &[5, SYSTEM, 6, 1, 0])?;
    poll(&mut s, FIRST)?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[..2], [0x88, 0x42]);
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(())
}

#[test]
fn protected_identify_uses_distinct_nonces_even_if_retry_is_cancelled() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.associate(1, FIRST)?;
    radio.install_key(1, &[9; 16], 1)?;
    radio.enable_encryption(1, FIRST)?;
    let key = ccmp::Key::new(&[9; 16], 1)?;
    let mut send = |sequence: u8, cancel| -> io::Result<()> {
        let identify = [4, SYSTEM, sequence, 0];
        radio.io.frames.borrow_mut().clear();
        radio.gip(1, FIRST, true, &identify)?;
        radio.received(1, Instant::now(), &[])?;
        radio.enable_encryption(1, FIRST)?; // duplicate confirmation
        if cancel {
            radio.received(1, Instant::now(), &[4, SYSTEM, 2, 1, 1])?;
        } else {
            radio
                .peers
                .get_mut(&1)
                .unwrap()
                .respond(&radio.io, Instant::now())?;
        }
        let mut frames = radio.io.frames.borrow_mut();
        let pn = 2 * u64::from(sequence) - 1;
        for (i, expected) in [(0, pn), (2, pn + 1)] {
            if i == 2 && cancel {
                assert_eq!(frames[i][0], 0xc8);
                continue;
            }
            let (header, body) = frames[i].split_first_chunk_mut::<26>().unwrap();
            let (number, command) = key.open(header, body).unwrap();
            assert_eq!((number.tid, number.value), (6, expected));
            assert_eq!(command, identify);
        }
        Ok(())
    };
    send(1, true)?;
    send(2, false)
}

#[test]
fn suspend_closes_pairing_and_cancels_only_unfinished_invitations() -> io::Result<()> {
    for invited in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        s.start_pairing(Instant::now())?;
        if invited {
            s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            assert!(s.bonds.invited(SECOND, Instant::now()));
        }
        s.prepare_sleep()?;
        assert_eq!(*s.r.io.beacons.borrow(), [true, false]);
        assert!(s.pair.opened_at.is_none() && s.pair.candidate.is_none());
        assert!(matches!(
            s.pair.feedback,
            Some(status::PairingFeedback::Cancelled)
        ));
        assert!(!s.bonds.admits(SECOND, Instant::now()));
        assert!(s.bonds.admits(FIRST, Instant::now()));
        assert_eq!(s.r.peers.len(), 1);
        assert_eq!(s.r.peers[&1].mac, FIRST);
    }
    Ok(())
}

#[test]
fn suspend_replaces_stale_work_and_uses_only_each_protected_peers_wakes() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let third = [0x72; 6];
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND, third]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    s.r.gip(1, FIRST, true, &gip::packet(5, SYSTEM, 8, &[1]))?;
    s.prepare_sleep()?;
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    for mut bad in [
        packet(third, 0, &[0; 14]),
        encrypted(FIRST, 1, 2, &input),
        encrypted(FIRST, 2, 3, &input),
        packet(SECOND, 0x1188, &input),
    ] {
        s.sleep_packet(&mut bad, Instant::now())?;
    }
    assert_eq!(s.clients.0.len(), 2);
    assert!(s.r.io.frames.borrow().is_empty());
    s.sleep_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), Instant::now())?;
    s.sleep_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    s.sleep_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), Instant::now())?;
    s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), Instant::now())?;
    s.sleep_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), Instant::now())?;
    let mut frames = s.r.io.frames.borrow_mut();
    assert_eq!(frames.len(), 4);
    for (i, frame) in frames.iter_mut().enumerate() {
        let (peer, key) = [(SECOND, 2), (FIRST, 1)][i % 2];
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(&header[4..10], peer);
        let (_, payload) = ccmp::Key::new(&[key; 16], 1)?.open(header, body).unwrap();
        if i < 2 {
            assert_eq!(&payload[4..], crate::gamepad::stop_rumble());
        } else {
            assert!(matches!(payload, [5, SYSTEM, _, 1, 4]));
        }
    }
    assert!(s.r.peers.values().all(|p| p.pending.borrow().is_empty()));
    Ok(())
}

#[test]
fn only_a_fresh_uplink_services_its_own_protected_queue() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    let command = gip::packet(5, SYSTEM, 8, &[1]);
    s.r.gip(1, FIRST, true, &command)?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    for mut bad in [
        encrypted(FIRST, 1, 2, &input), // replay
        encrypted(FIRST, 2, 3, &input), // wrong key
        packet(FIRST, 0x1188, &input),  // wrong protection
    ] {
        s.wifi_packet(&mut bad, Instant::now())?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    poll(&mut s, SECOND)?;
    assert_eq!(s.r.io.frames.borrow()[0][0], 0xc8);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    let mut sent = s.r.io.frames.borrow()[1].clone();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    assert_eq!(&header[..2], &[0x88, 0x42]);
    assert_eq!(&header[24..], [6, 0]);
    assert_eq!(&header[4..10], FIRST);
    assert_eq!(
        ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
        command
    );
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn sequence_wrap_and_confirmation_do_not_leak_cleartext_or_drop_protected_frames() -> io::Result<()>
{
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.associate(1, FIRST)?;
    radio.peers[&1].sequence.set(0xfff0);
    radio.received(1, Instant::now(), &[])?;
    radio.gip(1, FIRST, false, &super::super::security_complete(0, 3))?;
    radio.install_key(1, &[9; 16], 1)?;
    radio.enable_encryption(1, FIRST)?;
    let identify = [4, SYSTEM, 1, 0];
    radio.gip(1, FIRST, true, &identify)?;
    radio.enable_encryption(1, FIRST)?;
    radio.received(1, Instant::now(), &[])?;
    radio.received(1, Instant::now(), &[4, SYSTEM, 2, 1, 1])?;
    let frames = radio.io.frames.borrow();
    assert_eq!(frames.len(), 6);
    assert_eq!(&frames[1][22..24], &[0xf0, 0xff]);
    assert_eq!(&frames[2][24..], &wire::ENCRYPT_CONFIRM);
    assert_eq!(frames[2], frames[3]);
    assert_eq!(&frames[4][..2], &[0x88, 0x42]);
    assert_eq!(&frames[4][22..24], &[0, 0]);
    assert_eq!(&frames[5][..2], &[0xc8, 2]);
    assert_eq!(&frames[5][22..24], &[16, 0]);
    Ok(())
}

#[test]
fn simultaneous_handshakes_keep_each_pads_own_ack_window() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    radio.shared = true;
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    begin_security(&mut s, 1, FIRST)?;
    s.expire_wifi(Instant::now())?;
    assert!(s.r.peers[&1].next_empty.is_none());
    begin_pad_security(&mut s, 2, SECOND, 0x02ea)?;
    let at = Instant::now();
    s.expire_wifi(at)?;
    s.r.io.frames.borrow_mut().clear();
    for ms in [0, 8] {
        for mac in [FIRST, SECOND] {
            s.wifi_packet(
                &mut packet(mac, 0x11c8, &[1, 0]),
                at + Duration::from_millis(ms),
            )?;
        }
    }
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    for (slot, mac) in [(2, SECOND), (1, FIRST)] {
        let reply = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
        s.wifi_packet(
            &mut packet(mac, 0x1188, &reply),
            at + Duration::from_millis(16),
        )?;
        let frames = s.r.io.frames.borrow();
        let ack = frames.last().unwrap();
        assert_eq!(&ack[4..10], &mac);
        assert_eq!(&ack[26..30], &[1, SYSTEM, 7, 9]);
        assert!(s.r.io.last_setup.get());
        assert_eq!(s.clients.0[&slot].endpoints[&0].security_sequence, 2);
    }
    Ok(())
}

#[test]
fn shared_contention_spaces_empty_replies_without_delaying_setup() -> io::Result<()> {
    let original = (0x02d1, 1, 0, 14, metadata::SAMPLE.to_vec());
    for (product, major, minor, size, descriptor) in [original].into_iter().chain(v2_gamepads()) {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.shared = true;
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 1)?;
        assert!(s.r.peers[&1].next_empty.is_none());
        let identity = hello(0, 0x045e, product, [major, minor, 0, 0]);
        let identify = gip::packet(4, SYSTEM, 2, &descriptor);
        begin_discovery_for(&mut s, 2, SECOND, 2, &identity, &identify)?;
        drain(&mut s, 2)?;
        let start = Instant::now();
        s.expire_wifi(start)?;
        s.r.io.frames.borrow_mut().clear();
        let wake = || packet(SECOND, 0x11c8, &[1, 0]);
        s.wifi_packet(&mut wake(), start)?;
        let next = start + Duration::from_millis(8);
        s.wifi_packet(&mut wake(), next)?;
        assert_eq!(s.r.peers[&2].last_seen, next);
        assert_eq!(s.r.io.frames.borrow().len(), 1);
        assert!(s.r.io.last_setup.get());
        // The empty-reply deadline must not hold back a protected command.
        s.r.gip(2, SECOND, true, &gip::packet(4, SYSTEM, 7, &[]))?;
        s.wifi_packet(&mut wake(), start + Duration::from_millis(16))?;
        assert_eq!(s.r.io.frames.borrow().len(), 2);
        assert!(s.r.io.last_setup.get());
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 1, &identify),
            start + Duration::from_millis(24),
        )?;
        s.wifi_packet(&mut wake(), start + Duration::from_millis(32))?;
        let input = gip::packet(0x20, 0, 1, &vec![0; usize::from(size)]);
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 2, &input),
            start + Duration::from_millis(40),
        )?;
        s.expire_wifi(start + Duration::from_millis(48))?;
        assert!(s.clients.0[&2].input_ready(), "product {product:04x}");
        s.wifi_packet(&mut wake(), start + EMPTY_INTERVAL)?;
        assert!(!s.r.io.last_setup.get());
        assert!(s.clients.0[&1].input_ready());
    }
    Ok(())
}

#[test]
fn only_empty_replies_are_spaced_after_discovery() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    begin_protected_discovery(&mut s, 2, SECOND, 2)?;
    drain(&mut s, 2)?;
    let start = Instant::now();
    s.expire_wifi(start)?;
    s.r.io.frames.borrow_mut().clear();
    let wake = |mac| packet(mac, 0x11c8, &[1, 0]);
    let before = start + Duration::from_millis(8);
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut wake(mac), start)?;
        s.wifi_packet(&mut wake(mac), before)?;
        assert_eq!(
            s.r.peers[&s.clients.existing_slot(mac).unwrap()].last_seen,
            before
        );
    }
    // The other pad is still starting. It must receive both replies.
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    // Preserve the MT7922's measured keepalive spacing and distinct
    // traffic IDs even when other radios need compatibility fallbacks.
    assert_eq!(&s.r.io.frames.borrow()[0][24..26], &[0, 0]);
    s.wifi_packet(&mut wake(FIRST), start + Duration::from_millis(61))?;
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    let sequence = s.r.peers[&1].sequence.get();
    s.r.gip(1, FIRST, true, &[5, SYSTEM, 7, 1, 1])?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    let next = start + Duration::from_millis(61);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), next)?;
    assert_eq!(s.clients.0[&1].wireless(next).input_reports, 2);
    {
        let sent = s.r.io.frames.borrow();
        assert_eq!(sent.len(), 4);
        assert_eq!(&sent[3][..2], &[0x88, 0x42]);
        assert_eq!(&sent[3][22..24], &sequence.to_le_bytes());
        assert_eq!(&sent[3][24..26], &[6, 0]);
    }
    // A full socket hasn't delivered the keepalive. Retry on the next wake.
    let due = start + Duration::from_millis(62);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut wake(FIRST), due)?;
    assert_eq!(s.r.io.error.get(), None);
    s.wifi_packet(&mut wake(FIRST), due + Duration::from_millis(8))?;
    assert_eq!(s.r.io.frames.borrow().len(), 5);
    Ok(())
}

#[test]
fn polling_counts_fresh_data_and_polls_once_per_controller() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    s.r.io.frames.borrow_mut().clear();
    for n in 1..=125 {
        let at = now + Duration::from_millis(n * 8);
        let input = gip::packet(0x20, 0, n as u8, &[0; 14]);
        for _ in 0..2 {
            s.wifi_packet(&mut encrypted(FIRST, 1, n + 2, &input), at)?;
        }
        s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), at)?;
        s.wifi_packet(&mut packet(SECOND, 0x19c8, &[1, 0]), at)?;
    }
    let view = s.snapshot(now + Duration::from_secs(1));
    let data = serde_json::to_vec(&view)?;
    let view: status::Snapshot = serde_json::from_slice(&data)?;
    for (device, reports) in view.devices.iter().zip([125., 0.]) {
        let rate = device
            .wireless
            .as_ref()
            .unwrap()
            .wifi_polling
            .as_ref()
            .unwrap();
        assert_eq!((rate.wake_hz, rate.report_hz), (125., reports));
        assert_eq!((rate.intervals, rate.p95_us), (124, 8000));
    }
    // At 8 ms per wake, an empty response is due once every eight wakes.
    // The idle controller and the streaming controller have independent timers.
    let replies = s.r.io.frames.borrow();
    for mac in [FIRST, SECOND] {
        let empty = replies.iter().filter(|f| f[0] == 0xc8 && f[4..10] == mac);
        assert_eq!(empty.count(), 16);
    }
    Ok(())
}

#[test]
fn inactive_status_retires_only_the_reporting_gamepad() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    let inactive = gip::packet(3, SYSTEM, 4, &[0]);
    let accessory = gip::packet(3, SYSTEM | 1, 4, &[0]);
    for mut frame in [
        packet(FIRST, 0x1188, &inactive),
        encrypted(FIRST, 1, 2, &inactive), // stale packet number
        encrypted(FIRST, 1, 3, &accessory),
    ] {
        s.wifi_packet(&mut frame, Instant::now())?;
        assert!(s.clients.0[&1].input_ready());
    }
    s.wifi_packet(&mut encrypted(FIRST, 1, 4, &inactive), Instant::now())?;
    assert!(!s.clients.0.contains_key(&1));
    assert!(s.r.io.frames.borrow().iter().all(|f| f[0] != 0xa0));
    assert!(s.reconnects.0[0].pad.is_some());
    let view = s.snapshot(Instant::now());
    assert_eq!(
        view.offline[0].history.recent_disconnects[0].reason,
        "controller reported inactive status"
    );
    assert!(!s.expire_wifi(Instant::now())?);
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(SECOND, 2, 3, &input), Instant::now())?;
    assert_eq!(s.clients.0[&2].wireless(Instant::now()).input_reports, 2);
    Ok(())
}

#[test]
fn polling_survives_timeout_and_reauthentication_without_counting_outage() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    for n in 1..=125 {
        let input = gip::packet(0x20, 0, n as u8, &[0; 14]);
        s.wifi_packet(
            &mut encrypted(FIRST, 1, n + 2, &input),
            now + Duration::from_millis(8 * n),
        )?;
    }
    // Two seconds without a wake triggered the loss. They must not dilute the
    // preceding good second, nor be passed off as part of the next session.
    let lost = now + Duration::from_secs(3);
    assert!(s.expire_wifi(lost)?);
    assert!(!s.expire_wifi(lost)?);
    let offline = serde_json::to_value(s.snapshot(lost))?;
    let rate = &offline["offline"][0]["recent_disconnects"][0]["wifi_polling"];
    assert_eq!(rate["window_ms"], 1000);
    assert_eq!(rate["report_hz"], 125.);
    assert_eq!(rate["wake_hz"], 125.);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), lost)?;
    let rejoining = serde_json::to_value(s.snapshot(lost))?;
    let wireless = &rejoining["devices"][0]["wireless"];
    assert!(wireless.get("wifi_polling").is_none());
    assert_eq!(&wireless["recent_disconnects"][0]["wifi_polling"], rate);
    Ok(())
}

#[test]
fn failed_management_replies_leave_the_other_player_and_handshake_intact() -> io::Result<()> {
    use nix::libc::{EAGAIN, EBUSY, EINTR, ENETDOWN, ENOBUFS, ETIMEDOUT};
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let mut probe = packet(SECOND, 0x40, &[]);
    let mut assoc = packet(SECOND, 0, &[0; 14]);
    for errno in [ENOBUFS, EAGAIN, EBUSY, ETIMEDOUT, EINTR] {
        for request in [&mut probe, &mut assoc, &mut packet(FIRST, 0x20, &[0; 14])] {
            s.r.io.error.set(Some(errno));
            s.wifi_packet(request, Instant::now())?;
            assert!(s.r.io.error.get().is_none());
        }
    }
    assert!(s.r.io.frames.borrow().is_empty());
    assert_eq!(s.clients.0.len(), 1);
    assert_eq!(s.r.peers.len(), 1);
    s.wifi_packet(&mut assoc, Instant::now())?;
    s.clients.0.get_mut(&2).unwrap().link = Link::key_installed(1, Instant::now());
    s.r.install_key(2, &[2; 16], 1)?;
    s.r.gip(2, SECOND, false, &super::super::security_complete(0, 1))?;
    let mut confirm = packet(SECOND, 0x70, &wire::ENCRYPT_CONFIRM);
    s.r.io.error.set(Some(ETIMEDOUT));
    s.wifi_packet(&mut confirm, Instant::now())?;
    assert!(matches!(s.clients.0[&2].link, Link::KeyInstalled { .. }));
    assert_eq!(s.r.peers[&2].pending.borrow().len(), 1);
    s.wifi_packet(&mut confirm, Instant::now())?;
    assert!(s.clients.0[&2].link == Link::Encrypted);
    assert!(s.r.peers[&2].pending.borrow().is_empty());
    s.r.io.error.set(Some(EAGAIN));
    s.r.disassociate(SECOND)?;
    s.remove(2, "test")?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    s.r.io.error.set(Some(ENETDOWN));
    assert_eq!(
        s.wifi_packet(&mut assoc, Instant::now())
            .unwrap_err()
            .raw_os_error(),
        Some(ENETDOWN)
    );
    Ok(())
}

#[test]
fn rejected_submissions_do_not_consume_pairing_attempts() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
    s.start_pairing(Instant::now())?;
    let mut request = packet(FIRST, 0x70, &[0x70, 1]);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut request, Instant::now())?;
    assert!(s.pair.accepts(Instant::now()));
    assert!(!s.bonds.invited(FIRST, Instant::now()));
    assert_eq!(s.r.delivery.sent, 0);
    s.wifi_packet(&mut request, Instant::now())?;
    let until = s.pair.until;
    s.r.io.error.set(Some(nix::libc::EAGAIN));
    s.wifi_packet(&mut request, Instant::now())?;
    assert_eq!(s.r.delivery.sent, 1);
    s.wifi_packet(&mut request, Instant::now())?;
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.pair.until, until);
    Ok(())
}

#[test]
fn pending_rumble_uses_the_latest_levels_and_never_replays_an_expired_pulse() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let play = |endpoint, seq| gip::packet(9, endpoint, seq, &[0, 15, 0, 0, 60, 30, 20, 0, 0]);
    let stop = gip::packet(9, 0, 7, &crate::gamepad::stop_rumble());
    let other = play(1, 1);
    let system = gip::packet(5, SYSTEM, 3, &[1]);
    s.r.gip(1, FIRST, true, &play(0, 1))?;
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    poll(&mut s, FIRST)?;
    s.r.gip(1, FIRST, true, &other)?;
    s.r.gip(1, FIRST, true, &system)?;
    for seq in 1..=MAX_PENDING + 1 {
        s.r.gip(1, FIRST, true, &play(0, seq as u8))?;
    }
    s.r.gip(1, FIRST, true, &stop)?;
    assert!(!s.r.peers[&1].stalled.get());
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    for (time, expected) in [(now, other), (now, system), (later, stop)] {
        s.r.peers.get_mut(&1).unwrap().respond(&s.r.io, time)?;
        let mut sent = s.r.io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(
            ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
            expected
        );
    }
    s.r.gip(1, FIRST, true, &play(0, 8))?;
    s.r.peers.get_mut(&1).unwrap().respond(&s.r.io, later)?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert!(s.r.io.frames.borrow().iter().all(|frame| frame[0] == 0xc8));
    Ok(())
}

#[test]
fn temporary_tx_pressure_does_not_block_input_or_drop_the_command() -> io::Result<()> {
    use nix::libc;
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    s.r.io.error.set(Some(libc::ENOBUFS));
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    let command = gip::packet(5, SYSTEM, 8, &[1]);
    s.r.gip(1, FIRST, true, &command)?;
    s.r.io.error.set(Some(libc::EAGAIN));
    s.wifi_packet(&mut encrypted(FIRST, 1, 4, &input), Instant::now())?;
    for errno in [libc::EBUSY, libc::EINTR] {
        s.r.io.error.set(Some(errno));
        poll(&mut s, FIRST)?;
    }
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 3);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    poll(&mut s, FIRST)?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    let mut sent = s.r.io.frames.borrow()[0].clone();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    assert_eq!(
        ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
        command
    );
    s.r.io.error.set(Some(libc::ENETDOWN));
    assert_eq!(
        poll(&mut s, FIRST).unwrap_err().raw_os_error(),
        Some(libc::ENETDOWN)
    );
    Ok(())
}

#[test]
fn stalled_output_retires_only_that_peer_and_reassociation_starts_empty() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0, &[0; 14]), now)?;
    }
    // Identify retries supersede one another. Fill the queue with distinct
    // commands that cannot be coalesced and check the exact overflow boundary.
    for sequence in 1..=MAX_PENDING {
        s.r.gip(1, FIRST, false, &[5, SYSTEM, sequence as u8, 1, 0])?;
    }
    assert_eq!(s.r.peers[&1].pending.borrow().len(), MAX_PENDING);
    assert!(!s.r.peers[&1].stalled.get());
    s.r.gip(1, FIRST, false, &[4, SYSTEM, 1, 0])?;
    assert!(s.r.peers[&1].stalled.get());
    assert!(!s.expire_wifi(now)?);
    assert!(!s.r.peers.contains_key(&1));
    assert_eq!(s.r.peers[&2].mac, SECOND);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(())
}

#[test]
fn metadata_tx_status_never_reaches_the_input_handler() {
    for flags in [0x02, 0x22] {
        for no_ack in [0, 1] {
            let mut data = vec![0, 0, 11, 0, 0, 128, 2, 0, no_ack, 0, 0];
            data.extend(wire::frame(
                0x88 | ((flags as u16) << 8),
                AP,
                FIRST,
                &[0x10, 0, 4, 0x20, 1, 0],
            ));
            let frame = frames::parse(&mut data, AP, false).unwrap();
            assert_eq!(frame.peer, FIRST);
            assert!(
                matches!(frame.kind, Kind::Sent(Reply::Metadata { sequence: 0, request: 1 }, ack) if ack == (no_ack == 0))
            );
            for i in [12, 21, 27, 37, 38, 40] {
                let mut bad = data.clone();
                bad[i] ^= 1;
                assert!(frames::parse(&mut bad, AP, false).is_err());
            }
        }
    }
}

#[test]
fn generic_and_reference_cards_submit_the_same_bytes_across_backpressure() -> io::Result<()> {
    let plain = gip::packet(5, SYSTEM, 1, &[0]);
    let protected = gip::packet(5, SYSTEM, 2, &[1]);
    let mut expected_plain = wire::frame(0x0288, AP, FIRST, &[6, 0]);
    expected_plain[2] = 160;
    expected_plain.extend(&plain);
    let mut expected_protected = wire::frame(0x4288, AP, FIRST, &[6, 0]);
    expected_protected[2] = 160;
    let header = *expected_protected.first_chunk().unwrap();
    ccmp::Key::new(&[9; 16], 7)?.seal(&header, &protected, &mut expected_protected)?;
    expected_protected[22] = 16;
    let mut expected_null = wire::frame(0x02c8, AP, FIRST, &[0, 0]);
    expected_null[2] = 100;
    expected_null[22] = 32;

    for generic_card in [false, true] {
        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                generic_card,
                ..Recording::default()
            },
        );
        radio.associate(1, FIRST)?;
        radio.io.frames.borrow_mut().clear();
        let now = Instant::now();
        radio.gip(1, FIRST, false, &plain)?;
        radio.received(1, now, &[])?;
        assert!(radio.io.last_setup.get());
        radio.install_key(1, &[9; 16], 7)?;
        let station = radio.peers.get_mut(&1).unwrap();
        station.setup = false;
        station.next_empty = Some(now);
        radio.gip(1, FIRST, true, &protected)?;
        radio.io.error.set(Some(nix::libc::ENOBUFS));
        radio.received(1, now, &[])?;
        assert_eq!(radio.peers[&1].sequence.get(), 16);
        assert_eq!(radio.peers[&1].pending.borrow().len(), 1);
        radio.received(1, now, &[])?;
        assert!(!radio.io.last_setup.get());
        radio.received(1, now, &[])?;
        radio.received(1, now + EMPTY_INTERVAL - Duration::from_micros(1), &[])?;
        let frames = radio.io.frames.borrow();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0], expected_plain);
        assert_eq!(frames[1], expected_protected);
        assert_eq!(frames[2], expected_null);
    }
    Ok(())
}

#[test]
fn padded_identify_needs_explicit_flags_exact_layout_and_matching_request() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![36],
        Recording {
            generic_card: true,
            ..Recording::default()
        },
    );
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 7, &[]))?;
    poll(&mut s, FIRST)?;
    let frame = s.r.io.frames.borrow().last().unwrap().clone();
    // TSFT after an extended presence word, FLAGS, RATE, TX_FLAGS,
    // DATA_RETRIES. Include nonzero alignment bytes and a trailing FCS.
    let mut data = vec![0; 29];
    data[2] = 29;
    data[4..8].copy_from_slice(&0x8002_8007u32.to_le_bytes());
    data[24..29].copy_from_slice(&[0x30, 12, 0, 0, 2]);
    data.extend(&frame[..26]);
    data.extend([0xab, 0xcd]);
    data.extend(&frame[26..]);
    data.extend([1, 2, 3, 4]);
    assert!(frames::parse(&mut data, AP, false).is_err());
    for index in [
        24,
        26,
        29 + 1,
        29 + 4,
        29 + 10,
        29 + 16,
        29 + 22,
        29 + 24,
        29 + 25,
        29 + 28,
        29 + 29,
        29 + 31,
    ] {
        let mut bad = data.clone();
        bad[index] ^= if index == 24 {
            0x20
        } else if index == 26 {
            0x10
        } else {
            1
        };
        assert!(frames::parse(&mut bad, AP, true).is_err(), "index {index}");
    }
    for n in 0..data.len() {
        assert!(frames::parse(&mut data[..n], AP, true).is_err());
    }
    let mut extra = data.clone();
    extra.push(0);
    assert!(frames::parse(&mut extra, AP, true).is_err());
    for i in [26, 29 + 23, 29 + 30] {
        // failed, stale sequence, other request
        let mut unrelated = data.clone();
        unrelated[i] ^= 1;
        s.wifi_packet(&mut unrelated, Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    }
    s.wifi_packet(&mut data, Instant::now())?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert_eq!(s.r.peers[&1].polls, 1);
    Ok(())
}

#[test]
fn only_generic_cards_accept_additional_identify_status_layouts() -> io::Result<()> {
    for generic_card in [false, true] {
        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                generic_card,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 1, &[]))?;
        poll(&mut s, FIRST)?;
        // Empty extension word, RATE, alignment, TX flags, DATA_RETRIES.
        let mut status = vec![0, 0, 17, 0, 4, 128, 2, 128, 0, 0, 0, 0, 12, 0, 0, 0, 2];
        status.extend_from_slice(s.r.io.frames.borrow().last().unwrap());
        let mut wrong = status.clone();
        wrong[17 + 28] ^= 1;
        s.wifi_packet(&mut wrong, Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        s.wifi_packet(&mut status, Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().is_empty(), generic_card);
        assert_eq!(s.r.peers[&1].polls, 1);
    }
    Ok(())
}

#[test]
fn extended_radiotap_preserves_channel_signal_and_protected_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.io.generic_card = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    let frame = encrypted(FIRST, 1, 3, &input);
    let mut packet = vec![0; 512];
    packet[2..4].copy_from_slice(&512u16.to_le_bytes());
    // Channel and dBm antenna signal after two presence words.
    packet[4..8].copy_from_slice(&0x8000_0028u32.to_le_bytes());
    packet[12..14].copy_from_slice(&5180u16.to_le_bytes());
    packet[16] = (-54i8) as u8;
    packet.extend_from_slice(&frame[8..]);
    let parsed = frames::parse(&mut packet, AP, false).unwrap();
    assert_eq!((parsed.mhz, parsed.signal), (Some(5180), Some(-54)));
    for n in [8, 255, 511, 512, 535] {
        assert!(frames::parse(&mut packet[..n], AP, false).is_err());
    }
    for _ in 0..2 {
        s.wifi_packet(&mut packet.clone(), Instant::now())?;
    }
    // The second copy still has the same packet number.
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    Ok(())
}

#[test]
fn radiotap_padding_signal_fcs_address_and_truncation() {
    let mut data = vec![0, 0, 10, 0, 0x22, 0, 0, 0, 0x30, (-48i8) as u8];
    data.extend(&packet(FIRST, 0x1188, &[0, 0, 1, 2, 3])[8..]);
    data.extend([0; 4]);
    let frame = frames::parse(&mut data, AP, false).unwrap();
    assert_eq!(frame.signal, Some(-48));
    assert!(matches!(frame.kind, Kind::Data(_, [1, 2, 3])));
    for n in 0..data.len() - 3 {
        assert!(frames::parse(&mut data[..n], AP, false).is_err());
    }
    for (index, xor) in [
        (0, 1),
        (2, 0xff),
        (7, 128),
        (8, 0x40),
        (11, 4),
        (14, 1),
        (20, 1),
        (26, 1),
        (32, 1),
        (34, 128),
    ] {
        let mut wrong = data.clone();
        wrong[index] ^= xor;
        assert!(frames::parse(&mut wrong, AP, false).is_err(), "{index}");
    }
}

#[test]
#[ignore = "release-mode CPU timing, excludes radio, kernel and real uinput"]
fn wifi_processing_latency() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.expire_wifi(Instant::now())?; // include live polling measurements
    let mut samples = Vec::with_capacity(20_000);
    for pn in 3..=20_002 {
        let mut payload = [0; 14];
        payload[0] = ((pn & 1) as u8) << 4;
        let mut packet = encrypted(FIRST, 1, pn, &gip::packet(0x20, 0, pn as u8, &payload));
        let start = Instant::now();
        s.wifi_packet(&mut packet, start)?;
        samples.push(start.elapsed().as_nanos());
    }
    assert_eq!(
        s.clients.0[&1].wireless(Instant::now()).input_reports,
        20_001
    );
    samples.sort_unstable();
    println!(
        "Protected frame to recorded input, 20,000 samples, ns: p50 {} p95 {} p99 {} max {}",
        samples[9999], samples[18999], samples[19799], samples[19999]
    );
    Ok(())
}

#[test]
fn radio_switch_preserves_two_gamepads_and_requires_fresh_protected_input() -> io::Result<()> {
    use crate::gamepad::Pad;
    use crate::session::gamepads::tests::switch;
    use std::os::unix::net::UnixDatagram;

    let mut dongle = Wifi::new(AP, vec![44], Recording::default());
    let mut card = Wifi::new(AP, vec![36], Recording::default());
    let start = || Bonds::fixture([FIRST, SECOND]);
    let mut outgoing = Session::new(&mut dongle, false, Instant::now(), start());
    let mut incoming = Session::new(&mut card, false, Instant::now(), start());
    let mut readers = Vec::new();
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        connect(&mut outgoing, slot, mac, slot)?;
        let ep = outgoing
            .clients
            .0
            .get_mut(&slot)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        let (dev, reader) = UnixDatagram::pair()?;
        dev.set_nonblocking(true)?;
        reader.set_nonblocking(true)?;
        let mut pad = Pad::with_test_fd(ep.pad.as_ref().unwrap().profile, dev.into());
        pad.event_path = Some(format!("/dev/input/event{slot}"));
        pad.guide(true)?;
        assert!(reader.recv(&mut [0; 128])? > 0);
        ep.pad = Some(pad);
        readers.push(reader);
    }
    // One player was already offline before the radio switch.
    outgoing.link_lost(1, "test")?;
    let until = outgoing.reconnects.0[0].pad.as_ref().unwrap().until;
    switch(AP, &mut outgoing, &mut incoming)?;
    drop(outgoing);
    assert_eq!(incoming.snapshot(Instant::now()).connected, 0);
    assert!(incoming.reconnects.0[0].pad.as_ref().unwrap().until <= until);
    let mut bytes = [0; 2048];
    for reader in &readers {
        let n = reader.recv(&mut bytes)?;
        let size = size_of::<evdev::InputEvent>();
        assert!(n > 2 * size);
        assert!(
            bytes[..n]
                .chunks_exact(size)
                .all(|event| event[size - 4..] == [0; 4])
        );
    }
    for (slot, mac) in [(2, SECOND), (1, FIRST)] {
        let reader = &readers[usize::from(slot - 1)];
        begin_protected_discovery(&mut incoming, slot, mac, slot + 5)?;
        let input = gip::packet(0x20, 0, 3, &[0x10; 14]);
        incoming.wifi_packet(&mut encrypted(mac, slot, 10, &input), Instant::now())?;
        incoming.wifi_packet(&mut packet(mac, 0x1188, &input), Instant::now())?;
        assert!(incoming.clients.0[&slot].endpoints[&0].pad.is_none());
        assert_eq!(
            reader.recv(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let metadata = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
        incoming.wifi_packet(&mut encrypted(mac, slot + 5, 1, &metadata), Instant::now())?;
        assert!(!incoming.clients.0[&slot].connected());
        incoming.wifi_packet(&mut encrypted(mac, slot + 5, 2, &input), Instant::now())?;
        assert!(reader.recv(&mut bytes)? > 0);
        assert!(incoming.clients.0[&slot].connected());
    }
    let snapshot = incoming.snapshot(Instant::now());
    assert_eq!(snapshot.connected, 2);
    assert_eq!(
        snapshot.devices[0].endpoint.event_path.as_deref(),
        Some("/dev/input/event1")
    );
    assert_eq!(
        snapshot.devices[1].endpoint.event_path.as_deref(),
        Some("/dev/input/event2")
    );
    let mut back = Wifi::new(AP, vec![36], Recording::default());
    let mut restored = Session::new(&mut back, false, Instant::now(), start());
    switch(AP, &mut incoming, &mut restored)?;
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        let reader = &readers[usize::from(slot - 1)];
        reader.recv(&mut bytes)?; // release on the return switch
        connect(&mut restored, slot, mac, slot + 10)?;
        assert!(reader.recv(&mut bytes)? > 0);
    }
    Ok(())
}

#[test]
fn wake_test_requires_shutdown_then_new_encrypted_input_from_the_same_controller() -> io::Result<()>
{
    let now = Instant::now();
    for after in [FIRST, SECOND] {
        let mut test = wake::Trial::new(now);
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
        s.read_only = true;
        assert!(!test.observe(&s, now)?);
        assert!(test.ready(&s).is_err());
        assert!(test.resumed(now).is_err());
        connect(&mut s, 1, FIRST, 1)?;
        assert!(!test.observe(&s, now)?);
        test.ready(&s)?;
        assert!(s.wake_ready().is_err());
        s.prepare_sleep()?;
        assert!(s.wake_ready().is_err());
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        assert!(s.wake_ready().is_err());
        for _ in 0..3 {
            s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        }
        s.wake_ready()?;
        test.ready(&s)?;
        drop(s);
        drop(radio);
        test.resumed(now)?;
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
        s.read_only = true;
        assert!(!test.observe(&s, now)?);
        identify(&mut s, 1, after, 2)?;
        let now = Instant::now();
        let input = gip::packet(0x20, 0, 1, &[0; 14]);
        // A stale report sealed under the old session key is no evidence.
        s.wifi_packet(&mut encrypted(after, 1, 2, &input), now)?;
        assert!(!test.observe(&s, now)?);
        s.wifi_packet(&mut encrypted(after, 2, 2, &input), now)?;
        if after == FIRST {
            assert!(test.observe(&s, now)?);
        } else {
            assert!(test.observe(&s, now).is_err());
        }
    }
    Ok(())
}

#[test]
fn wake_test_times_out_or_rejects_ambiguous_input() -> io::Result<()> {
    let now = Instant::now();
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
    let mut test = wake::Trial::new(now);
    let late = now + Duration::from_secs(90);
    assert_eq!(
        test.observe(&s, late).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    connect(&mut s, 1, FIRST, 1)?;
    assert!(!test.observe(&s, now)?);
    assert!(test.observe(&s, late).is_err());
    connect(&mut s, 2, SECOND, 2)?;
    assert!(test.ready(&s).is_err());
    assert!(test.observe(&s, now).is_err());
    test.resumed(now)?;
    assert_eq!(
        test.observe(&s, now + Duration::from_secs(45))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    Ok(())
}

#[test]
fn polls_allow_exact_radiotap_padding_only_when_flagged() {
    let make = |flags, extra: &[u8]| {
        let mut v = vec![0, 0, 9, 0, 2, 0, 0, 0, flags];
        v.extend_from_slice(&packet(FIRST, 0x11c8, &[1, 0])[8..]);
        v.extend_from_slice(extra);
        v
    };
    let is_poll = |flags, extra: &[u8]| {
        matches!(
            frames::parse(&mut make(flags, extra), AP, false).map(|f| f.kind),
            Ok(Kind::Poll { tid: 1, .. })
        )
    };
    assert!(is_poll(0, &[]));
    assert!(is_poll(0x20, &[]));
    assert!(!is_poll(0, &[0, 0]));
    assert!(!is_poll(0x20, &[0, 0, 0]));
    assert!(is_poll(0x20, &[0, 0]));
    assert!(is_poll(0x30, &[0, 0, 1, 2, 3, 4]));
}

#[test]
fn refused_empty_reply_is_local_to_one_established_peer() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let start = Instant::now();
    s.expire_wifi(start)?;
    s.r.io.frames.borrow_mut().clear();
    let seq = s.r.peers[&1].sequence.get();
    s.r.io.error.set(Some(nix::libc::EOPNOTSUPP));
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), start)?;
    assert_eq!(s.r.io.error.get(), None);
    assert_eq!(s.r.peers[&1].sequence.get(), seq);
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(
            &mut encrypted(mac, slot, 3, &input),
            start + Duration::from_millis(8),
        )?;
        assert_eq!(
            s.clients.0[&slot]
                .wireless(start + Duration::from_millis(9))
                .input_reports,
            2
        );
    }
    assert!(s.r.peers[&1].skip_empty);
    assert!(!s.r.peers[&2].skip_empty);
    let due = start + Duration::from_millis(8) + EMPTY_INTERVAL;
    s.r.io.frames.borrow_mut().clear();
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), due)?;
    }
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    assert_eq!(&s.r.io.frames.borrow()[0][4..10], &SECOND);
    s.r.gip(1, FIRST, true, &[5, SYSTEM, 3, 1, 0])?;
    s.wifi_packet(
        &mut packet(FIRST, 0x11c8, &[1, 0]),
        due + Duration::from_millis(8),
    )?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(frames.len(), 2);
    assert_eq!(&frames[1][..2], &[0x88, 0x42]);
    assert_eq!(&frames[1][4..10], &FIRST);
    assert_eq!(&frames[1][22..24], &seq.to_le_bytes());
    drop(frames);
    s.r.remove(1)?;
    s.r.associate(1, FIRST)?;
    assert!(!s.r.peers[&1].skip_empty);
    Ok(())
}

#[test]
fn empty_reply_fallback_never_hides_setup_data_or_radio_errors() -> io::Result<()> {
    use nix::libc::{ENODEV, EOPNOTSUPP};
    for (setup, command, error) in [
        (true, false, EOPNOTSUPP),
        (false, true, EOPNOTSUPP),
        (false, false, ENODEV),
    ] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        if setup {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        } else {
            connect(&mut s, 1, FIRST, 1)?;
            s.expire_wifi(Instant::now())?;
        }
        if command {
            s.r.gip(1, FIRST, true, &[5, SYSTEM, 3, 1, 0])?;
        }
        s.r.io.error.set(Some(error));
        assert_eq!(poll(&mut s, FIRST).unwrap_err().raw_os_error(), Some(error));
        assert!(!s.r.peers[&1].skip_empty);
    }
    Ok(())
}

fn pairing_report(cookie: u64, sequence: u16, acked: bool) -> feedback::Report {
    feedback::Report {
        peer: FIRST,
        cookie,
        reply: Reply::Pairing(frames::PairingTx {
            sequence,
            rate_500kbps: None,
            retries: None,
        }),
        acked,
    }
}

#[test]
fn pairing_feedback_requires_the_current_peer_cookie_and_invitation() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
    s.start_pairing(now)?;
    s.wifi_packet(&mut request, now)?;
    let stale = pairing_report(s.r.io.cookie.get(), 11, true);
    s.start_pairing(now)?;
    s.wifi_packet(&mut request, now)?;
    let first = pairing_report(s.r.io.cookie.get(), 12, false);
    let deadline = s.pair.until;
    for ignored in [
        stale,
        feedback::Report {
            peer: SECOND,
            ..first
        },
        feedback::Report {
            reply: Reply::Encryption,
            ..first
        },
        pairing_report(first.cookie + 1, 12, false),
    ] {
        s.wifi_status(ignored, now)?;
    }
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (1, 0));
    assert!(!s.r.delivery.acknowledged);
    s.wifi_status(first, now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
    let second = pairing_report(s.r.io.cookie.get(), 13, true);
    s.wifi_status(pairing_report(first.cookie, 19, false), now)?;
    s.wifi_status(first, now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
    s.wifi_status(second, now)?;
    assert!(s.r.delivery.acknowledged);
    assert!(s.pair.retry_beacon.is_none());
    s.wifi_packet(&mut request, now)?;
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.pair.until, deadline);
    assert!(s.r.peers.is_empty());
    Ok(())
}

#[test]
fn pairing_feedback_from_both_paths_never_spends_two_retries() -> io::Result<()> {
    for monitor_first in [true, false] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        let first = pairing_report(s.r.io.cookie.get(), 123, false);
        if monitor_first {
            s.wifi_packet(&mut pairing_status(FIRST, 123, false), now)?;
        }
        s.wifi_status(first, now)?;
        s.wifi_packet(&mut pairing_status(FIRST, 123, false), now)?;
        assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
        assert!(s.r.io.stations.borrow().is_empty());
        assert_eq!(s.r.io.monitor_retries.get(), 1);
        s.wifi_packet(&mut pairing_status(FIRST, 124, false), now)?;
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        s.wifi_status(pairing_report(s.r.io.cookie.get(), 125, true), now)?;
        assert!(s.r.delivery.acknowledged);
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
        assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (3, 2));
    }
    Ok(())
}

#[test]
fn pairing_feedback_can_confirm_a_new_ap_failure_after_a_monitor_miss() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    let first = s.r.io.cookie.get();
    s.wifi_packet(&mut pairing_status(FIRST, 10, false), now)?;
    let retry = s.r.io.cookie.get();
    assert_ne!(first, retry);
    s.wifi_status(pairing_report(first, 0, false), now)?;
    assert_eq!(s.r.delivery.missed, 1);
    s.wifi_status(pairing_report(retry, 11, false), now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 2));
    Ok(())
}

#[test]
fn pairing_feedback_with_different_driver_sequences_is_inconclusive() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_status(pairing_report(s.r.io.cookie.get(), 0, false), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 123, false), now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
    assert!(s.r.io.stations.borrow().is_empty());
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    s.wifi_status(pairing_report(s.r.io.cookie.get(), 123, true), now)?;
    assert!(!s.r.delivery.acknowledged);
    Ok(())
}

#[test]
fn encryption_feedback_can_retry_only_the_pending_confirm_once() -> io::Result<()> {
    for acked in [true, false] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        let report = feedback::Report {
            peer: FIRST,
            cookie: s.r.io.cookie.get(),
            reply: Reply::Encryption,
            acked,
        };
        begin_protected_discovery(&mut s, 2, SECOND, 8)?;
        s.r.io.frames.borrow_mut().clear();
        let now = Instant::now();
        s.wifi_status(
            feedback::Report {
                peer: SECOND,
                ..report
            },
            now,
        )?;
        s.wifi_status(
            feedback::Report {
                cookie: s.r.io.cookie.get(),
                ..report
            },
            now,
        )?;
        assert!(s.r.io.frames.borrow().is_empty());
        s.wifi_status(report, now)?;
        s.wifi_status(report, now)?;
        s.wifi_packet(&mut encryption_status(FIRST, false), now)?;
        let frames = s.r.io.frames.borrow();
        if acked {
            assert!(frames.is_empty());
        } else {
            assert_eq!(
                *frames,
                [wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM)]
            );
        }
        assert!(matches!(
            s.r.peers[&2].encryption_reply.get(),
            EncryptionReply::AwaitingAck(_)
        ));
    }
    Ok(())
}
