//! Hardware experiment only. Link the same freestanding listener used for
//! offline tests into the test executable, never into the installed service.
use super::*;
#[cfg(xax_wake_ram)]
use crate::radio::handoff::ImageMode;
use crate::{
    bonds::Bonds,
    control_socket, power,
    radio::handoff::{Beacon as Radio, Stage},
    session::wifi::{frames, socket::Socket},
};

#[repr(C)]
struct Listener {
    beacon: [u8; 56],
    peers: [Mac; crate::session::MAX_SLOTS as usize],
    count: u8,
    phase: u8,
}
const _: () = assert!(size_of::<Listener>() == 154);

impl Default for Listener {
    fn default() -> Self {
        Self {
            beacon: [0; 56],
            peers: Default::default(),
            count: 0,
            phase: 0,
        }
    }
}

unsafe extern "C" {
    fn xax_wake_mt76(state: &mut Listener, channel: u8, rx: *const u8, size: usize) -> bool;
    fn xax_wake_prepare(state: &mut Listener, policy: *const u8, size: usize) -> bool;
    fn xax_wake_suspend(state: &mut Listener, radio: &Radio, channel: u8, enabled: bool) -> bool;
    fn xax_wake_signal(state: &mut Listener, suspended: bool, enabled: bool, idle_us: u32) -> bool;
    fn xax_wake_disarm(state: &mut Listener);
    fn xax_wake_receive(
        state: &mut Listener,
        channel: u8,
        fcs_ok: bool,
        frame: *const u8,
        size: usize,
    ) -> bool;
}

impl Listener {
    fn prepare(&mut self, policy: &[u8]) -> bool {
        // SAFETY: repr(C) matches listener.h. C copies the addresses during this call.
        unsafe { xax_wake_prepare(self, policy.as_ptr(), policy.len()) }
    }

    fn suspend(&mut self, radio: &Radio, channel: u8, enabled: bool) -> bool {
        // SAFETY: both structures match listener.h. C retains no references.
        unsafe { xax_wake_suspend(self, radio, channel, enabled) }
    }

    fn signal(&mut self, suspended: bool, enabled: bool, idle_us: u32) -> bool {
        // SAFETY: exclusive state. This is a decision only, with no USB I/O.
        unsafe { xax_wake_signal(self, suspended, enabled, idle_us) }
    }

    fn mt76(&mut self, channel: u8, rx: &[u8]) -> bool {
        // SAFETY: exclusive state and the full length of this RX buffer.
        unsafe { xax_wake_mt76(self, channel, rx.as_ptr(), rx.len()) }
    }

    fn receive(&mut self, channel: u8, good: bool, frame: &[u8]) -> bool {
        // SAFETY: C has exclusive state and a read-only slice, with no retained pointers.
        unsafe { xax_wake_receive(self, channel, good, frame.as_ptr(), frame.len()) }
    }
}

// Start with the closed beacon already running. A long silent prelude
// consumes the controller's reconnect window before the service can resume.
fn listen(
    radio: &Socket,
    listener: &mut Listener,
    channel: u8,
    stop: &AtomicBool,
) -> io::Result<()> {
    let start = Instant::now();
    let mut data = [0; 4096];
    let mut probes = 0;
    let mut reassociations = 0;
    while start.elapsed() < Duration::from_secs(30) {
        if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let Some(n) = radio.read(&mut data, Duration::from_millis(100))? else {
            continue;
        };
        let packet = &data[..n];
        if n < 8 || packet[0] != 0 || packet[5] & 0x80 != 0 {
            continue; // skip TX status
        }
        let len = usize::from(u16::from_le_bytes([packet[2], packet[3]]));
        if len < 8 || len > n {
            continue;
        }
        let (rt, mpdu) = packet.split_at(len);
        let Some((flags, _)) = frames::radiotap(rt) else {
            continue;
        };
        let frame = if flags & 0x10 != 0 {
            let Some((frame, _)) = mpdu.split_last_chunk::<4>() else {
                continue;
            };
            frame
        } else {
            mpdu
        };
        if listener.receive(channel, true, frame) {
            // Only the radio and the received frame are real in this test.
            // Simulate the earliest legal USB resume time for an armed bus.
            assert!(listener.signal(true, true, 5000));
            println!(
                "Matched a saved association after {} ms, {probes} probes, {reassociations} reassociations. Simulated USB wake only.",
                start.elapsed().as_millis()
            );
            return radio.interfaces.check();
        }
        let Some(parsed) = frames::parse(&mut data[..n], radio.interfaces.channels.mac) else {
            continue;
        };
        if !listener.peers[..usize::from(listener.count)].contains(&parsed.peer) {
            continue;
        }
        match parsed.kind {
            frames::Kind::Probe => probes += 1,
            frames::Kind::Reassociate => reassociations += 1,
            frames::Kind::Associate => {
                return Err(io::Error::other(
                    "listener missed a saved association accepted by Xax",
                ));
            }
            _ => {}
        }
    }
    radio.interfaces.check()?;
    Err(io::Error::other(format!(
        "No match, {probes} directed probes, {reassociations} reassociations."
    )))
}

fn receiver(sleeping: bool) -> io::Result<crate::usb::Adapter> {
    let port = std::env::var("XAX_TEST_PORT").map_err(io::Error::other)?;
    let adapter = crate::find(&port)?;
    let node = std::env::var("XAX_TEST_DEVNUM").map_err(io::Error::other)?;
    if fs::read_to_string(adapter.sysfs().join("devnum"))?.trim() != node {
        return Err(io::Error::other("receiver changed before the test"));
    }
    if Path::new(power::SLEEP).try_exists()? != sleeping {
        return Err(io::Error::other("sleep preparation state changed"));
    }
    Ok(adapter)
}

// Read live radio state. Only USB suspend and authorization are simulated.
// mt76 disables beacon slots briefly while updating SRAM and periodically
// shortens one interval for clock drift. Wait for a normal, stable slot.
fn check_beacon(
    adapter: &crate::usb::Adapter,
    mac: Mac,
    channel: u8,
) -> io::Result<(Listener, u32, Radio)> {
    // Bonds::open normally creates the state directory on first use.
    if !Bonds::state_dir()?.try_exists()? {
        return Err(io::Error::other("no saved controllers on this receiver"));
    }
    let mut policy = wire::beacon_frame(mac, channel, false);
    for peer in Bonds::open(mac)?.paired().keys() {
        policy.extend_from_slice(peer);
    }
    let mut listener = Listener::default();
    if !listener.prepare(&policy) {
        return Err(io::Error::other(
            "expected 1–16 valid saved controller addresses",
        ));
    }
    let start = Instant::now();
    let (revision, radio) = loop {
        let (revision, sample) = adapter.wake_beacon()?;
        if (sample.bypass & 0xffff != 0xffff && sample.beacon_time & 0xffff != 100 * 16 - 1)
            || start.elapsed() >= Duration::from_millis(250)
        {
            break (revision, sample);
        }
        thread::sleep(Duration::from_millis(25));
    };
    if !listener.suspend(&radio, channel, true) {
        return Err(io::Error::other(
            "no matching closed beacon in slot zero. Check pairing and the active channel",
        ));
    }
    Ok((listener, revision, radio))
}

#[test]
#[ignore = "read-only check of the active receiver, run tests/wake-listener.sh --inspect"]
fn receiver_wake_inspect() -> io::Result<()> {
    let adapter = receiver(false)?;
    let (name, ifindex) = adapter.station()?;
    let nl = Nl80211::open()?;
    let phy = number(&query(&nl, ifindex)?, WIPHY).ok_or_else(invalid)?;
    let radio = Path::new("/sys/class/net").join(name).join("phy80211");
    let mac = receiver_address(fs::read_to_string(radio.join("macaddress"))?.trim())?;
    let ap = index(&radio.join(format!("device/net/xax{phy}ap")))?;
    let active_channel = || {
        let info = query(&nl, ap)?;
        if number(&info, WIPHY) != Some(phy)
            || number(&info, IFTYPE) != Some(AP)
            || get(&info, MAC) != Some(&mac)
        {
            return Err(invalid());
        }
        CHANNELS
            .into_iter()
            .find(|&ch| number(&info, FREQ) == Some(frequency(ch)))
            .ok_or_else(invalid)
    };
    let channel = active_channel()?;
    let (listener, _, _) = check_beacon(&adapter, mac, channel)?;
    if active_channel()? != channel || adapter.station()?.1 != ifindex {
        return Err(io::Error::other(
            "receiver or channel changed during inspection",
        ));
    }
    println!(
        "Port {}, channel {channel}. Verified the closed hardware beacon and {} saved address(es). No suspend or wake command sent.",
        adapter.port, listener.count
    );
    Ok(())
}

#[test]
#[ignore = "exclusive idle USB receiver, run tests/wake-listener.sh"]
fn receiver_wake_discovery() -> io::Result<()> {
    trial(None)
}

#[test]
#[ignore = "detaches the selected external receiver, run tests/wake-listener.sh --handoff"]
fn receiver_wake_handoff() -> io::Result<()> {
    match std::env::var("XAX_TEST_MODE").as_deref() {
        Ok("handoff") => trial(Some(Stage::Detach)),
        Ok("handoff-reset") => trial(Some(Stage::Reset)),
        Ok("handoff-rebind") => trial(Some(Stage::Rebind)),
        #[cfg(xax_wake_ram)]
        Ok("handoff-ram") => trial(Some(Stage::Ram)),
        #[cfg(xax_wake_ram)]
        Ok("handoff-rx") => trial(Some(Stage::Image(ImageMode::Receive))),
        #[cfg(xax_wake_ram)]
        Ok("handoff-wake") => trial(Some(Stage::Image(ImageMode::PortWake))),
        #[cfg(xax_wake_ram)]
        Ok("handoff-sleep") => trial(Some(Stage::Image(ImageMode::SystemWake))),
        #[cfg(xax_wake_ram)]
        Ok("handoff-return") => trial(Some(Stage::Image(ImageMode::Return))),
        _ => Err(io::Error::other("explicit handoff test required")),
    }
}

fn trial(handoff: Option<Stage>) -> io::Result<()> {
    let adapter = receiver(false)?;
    if handoff.is_some() && !crate::radio::handoff::supported(&adapter) {
        return Err(io::Error::other(
            "handoff requires a compatible original or slim adapter",
        ));
    }
    let channel = std::env::var("XAX_TEST_CHANNEL")
        .map_err(io::Error::other)?
        .parse::<u8>()
        .map_err(io::Error::other)?;
    let stop = crate::stop_signals()?;
    let active = power::active_lock(&adapter.sysfs(), Path::new(power::SLEEP), &stop)?
        .ok_or(io::ErrorKind::Interrupted)?;
    let (name, ifindex) = adapter.station()?;
    let plan = Plan::inspect(
        &name,
        Mode::Receiver {
            ifindex,
            resume: Some(channel),
        },
        false,
    )?;
    if plan.scan[0] != channel {
        return Err(io::Error::other(
            "requested channel unavailable on this receiver",
        ));
    }
    let mac = plan.mac;
    let _reservation = control_socket::reserve(mac)?;
    let radio = Socket::bind(plan.start()?, mac)?;
    // Allow the first beacon interval to elapse after starting the AP.
    thread::sleep(Duration::from_millis(125));
    let sleeping = handoff.as_ref().is_some_and(Stage::system_sleep);
    if sleeping {
        println!(
            "Suspend the PC within 60 seconds. Once it is asleep, turn on a paired controller. If the PC stays asleep for 15 seconds, wake it manually."
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        while !Path::new(power::SLEEP).try_exists()? {
            if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                return Err(io::Error::other(
                    "no sleep request, leaving Linux in control",
                ));
            }
            thread::sleep(power::POLL);
        }
    }
    let (mut listener, revision, before) = check_beacon(&adapter, mac, channel)?;
    radio.interfaces.check()?;
    if let Some(stage) = handoff {
        let current = receiver(sleeping)?;
        if current.node != adapter.node
            || current.pid != adapter.pid
            || current.station()?.1 != ifindex
            || stop.load(Ordering::Relaxed)
        {
            return Err(io::Error::other("receiver changed or test canceled"));
        }
        println!(
            "Channel {channel}, closed beacon verified. Before detach MAC {:08x}, bypass {:08x}, timer {:08x}",
            before.mac_ctrl, before.bypass, before.beacon_time
        );
        let peers = &listener.peers[..usize::from(listener.count)];
        return crate::radio::handoff::run(
            &current, revision, &before, peers, stage, &stop, &active,
        );
    }
    println!(
        "Port {}, channel {channel}. Closed beacon verified in SRAM. Turn on one saved controller now. It will flash until normal service resumes.",
        adapter.port
    );
    listen(&radio, &mut listener, channel, &stop)
}

const CHANNEL: u8 = 153;
const A: Mac = [2, 9, 8, 7, 6, 1];
const B: Mac = [2, 9, 8, 7, 6, 2];
const AP_MAC: Mac = wire::tests::AP;

// Original 045e:02e6 while running mt76x2u with a closed Xax AP. The
// descriptor is followed by our beacon and the six-byte mac80211 TIM.
fn snapshot(channel: u8) -> Radio {
    let mut slot = [0; 84];
    slot[..8].copy_from_slice(&[8, 0, 0, 0x20, 2, 0xff, 62, 0]);
    slot[20..76].copy_from_slice(&wire::beacon_frame(AP_MAC, channel, false));
    slot[76..82].copy_from_slice(&[5, 4, 0, 1, 0, 0]);
    Radio {
        mac_ctrl: 12,
        bypass: 0xff7f,
        beacon_time: 0x1f0640,
        slot,
    }
}

fn listening(peers: &[Mac]) -> Listener {
    let mut listener = Listener::default();
    assert!(listener.prepare(&policy(peers)));
    assert!(listener.suspend(&snapshot(CHANNEL), CHANNEL, true));
    listener
}

fn policy(peers: &[Mac]) -> Vec<u8> {
    let mut bytes = wire::beacon_frame(AP_MAC, CHANNEL, false);
    bytes.extend(peers.as_flattened());
    bytes
}

fn request(sender: Mac) -> Vec<u8> {
    let mut frame = wire::frame(0, sender, AP_MAC, &[0; 14]);
    frame[16..22].copy_from_slice(&AP_MAC);
    frame
}

#[test]
fn exactly_one_wake_per_arm_across_saved_controllers() {
    let mut listener = Listener::default();
    let frame = request(B);
    assert!(!listener.receive(CHANNEL, true, &frame));
    let radio = snapshot(CHANNEL);
    assert!(listener.prepare(&policy(&[A, B])));
    assert!(!listener.receive(CHANNEL, true, &frame));
    assert!(listener.suspend(&radio, CHANNEL, true));
    assert!(!listener.signal(true, true, 5000));
    assert!(listener.receive(CHANNEL, true, &frame));
    for idle in [3000, 4999] {
        assert!(!listener.signal(true, true, idle));
    }
    assert!(!listener.receive(CHANNEL, true, &frame));
    assert!(!listener.receive(CHANNEL, true, &request(A)));
    assert!(listener.signal(true, true, 5000));
    assert!(!listener.signal(true, true, 5001));
    assert!(!listener.suspend(&radio, CHANNEL, true));
    assert!(listener.prepare(&policy(&[A])));
    assert!(listener.suspend(&radio, CHANNEL, true));
    assert!(!listener.receive(CHANNEL, true, &frame));
    assert!(listener.receive(CHANNEL, true, &request(A)));
    assert!(listener.signal(true, true, u32::MAX));
}

#[test]
fn resume_reset_and_lost_permission_cancel_pending_wake() {
    let mut listener = Listener::default();
    let radio = snapshot(CHANNEL);
    assert!(listener.prepare(&policy(&[A])));
    assert!(!listener.suspend(&radio, CHANNEL, false));
    assert!(!listener.suspend(&radio, CHANNEL, true));
    for (suspended, enabled) in [(false, true), (true, false), (false, false)] {
        for pending in [false, true] {
            let mut listener = listening(&[A]);
            if pending {
                assert!(listener.receive(CHANNEL, true, &request(A)));
            }
            assert!(!listener.signal(suspended, enabled, 5000));
            assert!(!listener.signal(true, true, 5000));
            assert!(!listener.receive(CHANNEL, true, &request(A)));
        }
    }
    let mut listener = listening(&[A]);
    assert!(listener.receive(CHANNEL, true, &request(A)));
    // SAFETY: exclusive, initialized listener with no external allocations.
    unsafe { xax_wake_disarm(&mut listener) };
    assert!(!listener.signal(true, true, 5000));
    assert!(!listener.suspend(&radio, CHANNEL, true));
}

#[test]
fn require_active_closed_beacon_on_the_selected_channel() {
    let good = snapshot(CHANNEL);
    let reject = |radio: Radio, channel| {
        let mut listener = Listener::default();
        assert!(listener.prepare(&policy(&[A])));
        assert!(!listener.suspend(&radio, channel, true));
        assert!(!listener.suspend(&good, CHANNEL, true));
        assert!(!listener.receive(CHANNEL, true, &request(A)));
    };
    reject(good, 44);
    for bit in [1, 2, 4, 8] {
        reject(
            Radio {
                mac_ctrl: good.mac_ctrl ^ bit,
                ..good
            },
            CHANNEL,
        );
    }
    for bypass in [0xffff, 0xff3f, 0] {
        reject(Radio { bypass, ..good }, CHANNEL);
    }
    for bit in [0, 16, 17, 18, 19, 20] {
        reject(
            Radio {
                beacon_time: good.beacon_time ^ (1 << bit),
                ..good
            },
            CHANNEL,
        );
    }
    for offset in [0, 4, 5, 6, 7].into_iter().chain(20..82) {
        let mut changed = good;
        changed.slot[offset] ^= 1;
        reject(changed, CHANNEL);
    }
}

#[test]
fn reject_foreign_malformed_or_unrelated_frames_without_losing_the_arm() {
    let mut listener = listening(&[A]);
    let mut frame = request(A);
    for size in 0..28 {
        assert!(!listener.receive(CHANNEL, true, &frame[..size]));
    }
    assert!(!listener.receive(CHANNEL, false, &frame));
    assert!(!listener.receive(36, true, &frame));
    for offset in 4..22 {
        frame[offset] ^= 2;
        assert!(!listener.receive(CHANNEL, true, &frame));
        frame[offset] ^= 2;
    }
    for control in 1..=255 {
        frame[0] = control;
        assert!(!listener.receive(CHANNEL, true, &frame));
    }
    frame[0] = 0;
    for invalid in [1, 2, 4, 0x20, 0x40, 0x80] {
        frame[1] = invalid;
        assert!(!listener.receive(CHANNEL, true, &frame));
    }
    frame[1] = 0x18;
    frame[22] = 1;
    assert!(!listener.receive(CHANNEL, true, &frame));
    frame[22] = 0x10;
    assert!(listener.receive(CHANNEL, true, &frame));
}

#[test]
fn invalid_configuration_clears_any_previous_or_partial_arm() {
    let peers: [Mac; 17] = std::array::from_fn(|i| [2, 1, 1, 1, 0, i as u8]);
    let mut listener = listening(&peers[..16]);
    assert!(listener.receive(CHANNEL, true, &request(peers[15])));
    for invalid in [
        policy(&[]),
        policy(&peers),
        policy(&[A, A]),
        policy(&[A, [0; 6]]),
        policy(&[A, [1; 6]]),
        policy(&[A, AP_MAC]),
        policy(&[A, B])[..67].to_vec(),
    ] {
        let mut listener = listening(&[A]);
        assert!(listener.receive(CHANNEL, true, &request(A)));
        assert!(!listener.prepare(&invalid));
        assert!(!listener.signal(true, true, 5000));
        assert!(!listener.suspend(&snapshot(CHANNEL), CHANNEL, true));
        assert!(!listener.receive(CHANNEL, true, &request(A)));
    }
}

#[test]
fn arm_only_closed_beacons_and_preserve_the_channel_and_address() {
    let mut listener = Listener::default();
    for channel in CHANNELS {
        let mut bytes = wire::beacon_frame(AP_MAC, channel, false);
        bytes.extend(A);
        assert!(listener.prepare(&bytes));
        assert_eq!(listener.beacon, bytes[..56]);
        assert!(listener.suspend(&snapshot(channel), channel, true));
        assert!(listener.receive(channel, true, &request(A)));
        let mut open = wire::beacon_frame(AP_MAC, channel, true);
        open.extend(A);
        assert!(!listener.prepare(&open));
        assert!(!listener.signal(true, true, 5000));
    }
    for offset in 0..56 {
        let mut bytes = policy(&[A]);
        bytes[offset] ^= 0xff;
        if offset == 50 {
            bytes[offset] = 0;
        }
        assert!(!listener.prepare(&bytes));
    }
}

#[test]
fn receiver_descriptor_checks_errors_length_and_fragmentation() {
    let mut listener = listening(&[A]);
    let mut rx = vec![0; 32];
    rx[0] = 0x90;
    rx[6] = 38;
    rx.extend(request(A));
    for size in 0..rx.len() {
        assert!(!listener.mt76(CHANNEL, &rx[..size]));
    }
    for (offset, flag) in [(0, 8), (1, 1), (1, 2), (1, 4), (7, 1)] {
        rx[offset] |= flag;
        assert!(!listener.mt76(CHANNEL, &rx));
        rx[offset] &= !flag;
    }
    rx[6] = 27;
    assert!(!listener.mt76(CHANNEL, &rx));
    rx[6] = 38;
    assert!(listener.mt76(CHANNEL, &rx));
    assert!(!listener.mt76(CHANNEL, &rx));
    assert!(listener.signal(true, true, 5000));
}
