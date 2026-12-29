// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Hand external Xbox adapters back to Linux after sleep or a failed warm probe.
//! The diagnostic stages are compiled only in the hardware test harness.
use super::{Port, Reg, Transfers, io, loader, loader::ram};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

// The USB model determines the upload order. The chip determines whether
// Linux holds the ROM patch semaphore. Both revisions occur on the slim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Receiver {
    Original,
    Slim7632,
    Slim7612,
}

impl Receiver {
    pub(crate) fn detect(pid: &str, revision: u32) -> io::Result<Self> {
        match (pid, revision) {
            ("02e6", 0x76320044) => Ok(Self::Original),
            ("02fe", 0x76320044) => Ok(Self::Slim7632),
            ("02fe", 0x76120044) => Ok(Self::Slim7612),
            _ => Err(io::Error::other(format!(
                "unsupported receiver 045e:{pid} revision {revision:08x}"
            ))),
        }
    }

    pub(super) fn revision(self) -> u32 {
        match self {
            Self::Original | Self::Slim7632 => 0x76320044,
            Self::Slim7612 => 0x76120044,
        }
    }

    pub(super) fn slim(self) -> bool {
        self != Self::Original
    }
}

pub(crate) enum Stage {
    #[cfg(xax_wake_lab)]
    Detach,
    #[cfg(xax_wake_lab)]
    Reset,
    #[cfg(xax_wake_lab)]
    Rebind,
    #[cfg(xax_wake_ram)]
    Ram,
    Image(ImageMode),
}

impl Stage {
    fn image(&self) -> Option<ImageMode> {
        match self {
            Self::Image(mode) => Some(*mode),
            #[cfg(xax_wake_lab)]
            _ => None,
        }
    }

    pub(crate) fn system_sleep(&self) -> bool {
        match self.image() {
            Some(ImageMode::Continuous) => true,
            #[cfg(xax_wake_ram)]
            Some(ImageMode::SystemWake) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageMode {
    Continuous,
    #[cfg(xax_wake_ram)]
    Receive,
    #[cfg(xax_wake_ram)]
    PortWake,
    #[cfg(xax_wake_ram)]
    SystemWake,
    #[cfg(xax_wake_ram)]
    Return,
}

impl ImageMode {
    pub(super) fn flags(self) -> u32 {
        match self {
            Self::Continuous => 64,
            #[cfg(xax_wake_ram)]
            Self::Receive => 8,
            #[cfg(xax_wake_ram)]
            Self::PortWake | Self::SystemWake => 16,
            #[cfg(xax_wake_ram)]
            Self::Return => 32,
        }
    }

    pub(super) fn wake_controls(self) -> bool {
        match self {
            #[cfg(xax_wake_ram)]
            Self::Receive => false,
            _ => true,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Beacon {
    pub mac_ctrl: u32,
    pub bypass: u32,
    pub beacon_time: u32,
    pub slot: [u8; 84],
}
const _: () = assert!(size_of::<Beacon>() == 96);

impl Beacon {
    pub fn read(read: impl Fn(u16) -> io::Result<u32>) -> io::Result<Self> {
        let mut snapshot = Self {
            mac_ctrl: read(0x1004)?,
            bypass: read(0x108c)?,
            beacon_time: read(0x1114)?,
            slot: [0; 84],
        };
        // Some cold/inactive receivers time out when accessing SRAM.
        if snapshot.mac_ctrl & 15 == 12 {
            snapshot.read_slot(read)?;
        }
        Ok(snapshot)
    }

    fn read_slot(&mut self, read: impl Fn(u16) -> io::Result<u32>) -> io::Result<()> {
        for (i, word) in self.slot.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            word.copy_from_slice(&read(0xc000 + 4 * i as u16)?.to_le_bytes());
        }
        Ok(())
    }
}

fn measure(bus: Port<'_>, before: &Beacon, wait: impl FnOnce()) -> io::Result<()> {
    let read = |offset| Reg(offset).get(bus);
    let after = Beacon::read(read)?;
    wake_trace!(
        "After detach MAC {:08x}, bypass {:08x}, timer {:08x}, same beacon slot {}",
        after.mac_ctrl,
        after.bypass,
        after.beacon_time,
        after.slot == before.slot
    );
    if after != *before {
        return Err(io::Error::other(
            "closed beacon or radio controls changed during detach",
        ));
    }
    // Sample MT_TX_STA_0 only after the driver releases its statistics.
    // Discard the first clear-on-read value. TSF is in microseconds.
    read(0x170c)?;
    let start = read(0x111c)?;
    wait();
    let elapsed = read(0x111c)?.wrapping_sub(start);
    let beacons = read(0x170c)? >> 16;
    wake_trace!("After detach TSF advanced {elapsed} us, beacon count {beacons}");
    if !(250_000..=750_000).contains(&elapsed)
        || !(2..=8).contains(&beacons)
        || Beacon::read(read)? != *before
    {
        return Err(io::Error::other(
            "could not confirm continued beacon operation",
        ));
    }
    Ok(())
}

pub(super) fn observe(usb: &dyn Transfers, before: &Beacon, wait: impl FnOnce()) -> io::Result<()> {
    let bus = Port(usb);
    let result = measure(bus, before, wait);
    // Even on a failed measurement, leave the detached radio silent.
    stop_mac(bus)?;
    wake_trace!("Detached MAC transmit and receive disabled.");
    result
}

fn stop_mac(bus: Port<'_>) -> io::Result<()> {
    // Clear only the MAC TX and RX enables. Never write a failed read back.
    let ctrl = Reg(0x1004).get(bus)?;
    if ctrl == u32::MAX {
        return Err(io::Error::other(
            "unreadable MAC control, unplug the receiver",
        ));
    }
    if ctrl & 12 != 0 {
        Reg(0x1004).put(bus, ctrl & !12)?;
        Reg(0x1004).expect(bus, 12, 0)?;
    }
    Ok(())
}

// Compare a quiescent radio on both sides of the vendor request. The USB
// driver reads MT_MCU_COM_REG0 bit 0 for firmware ready. An unchanged bit
// cannot establish that the bootloader took over, even if TSF still ticks.
pub(super) fn quiet_sample(bus: Port<'_>, before: &Beacon, stage: &str) -> io::Result<u32> {
    let read = |offset| Reg(offset).get(bus);
    let ready = read(0x730)?;
    let mac = read(0x1004)?;
    let bypass = read(0x108c)?;
    let timer = read(0x1114)?;
    wake_trace!("{stage} MCU {ready:08x}, MAC {mac:08x}, bypass {bypass:08x}, timer {timer:08x}");
    if ready == u32::MAX
        || mac != before.mac_ctrl & !12
        || bypass != before.bypass
        || timer != before.beacon_time
    {
        return Err(io::Error::other("unexpected radio controls, skipping SRAM"));
    }
    Reg(0x1200).expect(bus, 3, 0)?; // MT_MAC_STATUS, both paths idle
    let mut snapshot = *before;
    snapshot.read_slot(read)?;
    if snapshot.slot != before.slot {
        return Err(io::Error::other("closed beacon slot changed"));
    }
    Ok(ready)
}

pub(super) fn check_reset(
    bus: Port<'_>,
    receiver: Receiver,
    before: &Beacon,
    wait: impl FnOnce(),
) -> io::Result<()> {
    if Reg(0).get(bus)? != receiver.revision() || before.mac_ctrl & 15 != 12 {
        return Err(io::Error::other(
            "unsupported receiver revision for native wake",
        ));
    }
    if quiet_sample(bus, before, "Before reset")? & 1 == 0 {
        return Err(io::Error::other("stock firmware was not ready"));
    }
    let tsf = Reg(0x111c);
    let start = tsf.get(bus)?;
    wake_trace!("Sending one MCU reset with TX and RX off.");
    let result = (|| {
        loader::vendor_reset(bus)?;
        let mid = tsf.get(bus)?;
        wait();
        let end = tsf.get(bus)?;
        let across = mid.wrapping_sub(start);
        let advance = end.wrapping_sub(mid);
        wake_trace!("TSF advanced {across} us across reset, then {advance} us over 50 ms.");
        let ready = quiet_sample(bus, before, "After reset")?;
        wake_trace!("Same closed beacon slot. MAC still disabled.");
        if ready & 1 != 0 {
            return Err(io::Error::other("MCU ready stayed set, reset inconclusive"));
        }
        if !(4_000..=250_000).contains(&across) || !(35_000..=150_000).contains(&advance) {
            return Err(io::Error::other("radio clock continuity unconfirmed"));
        }
        Ok(())
    })();
    stop_mac(bus)?;
    result
}

fn boot_state(bus: Port<'_>, stage: &str) -> io::Result<()> {
    use super::transport::Register::System;
    // Fixed system controls only. These use a different USB request from
    // the MAC register space, even at the same numerical address.
    let sys = [
        System(0x200).get(bus)?,
        System(0x204).get(bus)?,
        System(0x20c).get(bus)?,
    ];
    let status = System(0x230).get(bus)?;
    wake_trace!(
        "{stage} SYS 200={:08x} 204={:08x} 20c={:08x} 230={status:08x}",
        sys[0],
        sys[1],
        sys[2]
    );
    if sys != [1, 0x6801, 0x100] {
        return Err(io::Error::other(
            "unexpected system controls, unplug the receiver",
        ));
    }
    Ok(())
}

// mt76x2u_mcu_load_rom_patch takes SEMAPHORE_03 by reading it. On a
// warm probe the "already applied" return skips the normal release.
// MT7612 skips that lock entirely. Even a read would take it.
pub(super) fn release_patch_lock(bus: Port<'_>, receiver: Receiver) -> io::Result<()> {
    if Reg(0).get(bus)? != receiver.revision() || Reg(0x730).get(bus)? & 1 != 0 {
        return Err(io::Error::other("expected an idle receiver"));
    }
    let clock = idle_patch_clock(bus)?;
    if receiver != Receiver::Slim7612 {
        if clock != 0x1001 {
            return Err(io::Error::other("unexpected loader clock after reset"));
        }
        unlock_patch(bus)?;
    }
    Ok(())
}

fn idle_patch_clock(bus: Port<'_>) -> io::Result<u32> {
    if Reg(0x1004).get(bus)? != 0 || Reg(0x1200).get(bus)? & 3 != 0 {
        return Err(io::Error::other("expected an idle receiver"));
    }
    // mt76 uses MT_MCU_CLOCK_CTL bit 0 for E3 patch readiness. Other
    // bits can differ between a failed driver probe and a loader reset.
    let clock = Reg(0x708).get(bus)?;
    if clock == u32::MAX || clock & 1 == 0 {
        return Err(io::Error::other(format!(
            "receiver ROM patch is not ready (clock {clock:08x})"
        )));
    }
    Ok(clock)
}

// Reading a free semaphore takes it. Always give it back, but only report
// a stale lock if it was already held under our exclusive USB claim.
fn unlock_patch(bus: Port<'_>) -> io::Result<bool> {
    let semaphore = Reg(0x7bc);
    let previous = semaphore.get(bus)?;
    if previous > 1 {
        return Err(io::Error::other("unexpected ROM patch semaphore"));
    }
    semaphore.put(bus, 1)?;
    wake_trace!("Released the ROM patch semaphore for Linux (previous value {previous}).");
    Ok(previous == 0)
}

// Linux stops the MAC on probe failure, but the previous stock firmware
// can still be resident. Do not reset it or touch a partial RAM upload.
pub(super) fn warm_probe(bus: Port<'_>, pid: &str) -> io::Result<bool> {
    let receiver = Receiver::detect(pid, Reg(0).get(bus)?)?;
    if receiver == Receiver::Slim7612 {
        return Ok(false);
    }
    let mcu = Reg(0x730).get(bus)?;
    if !matches!(mcu, 0 | 0x801140fa | 0x801140fb) {
        return Err(io::Error::other(format!(
            "unexpected receiver MCU state {mcu:08x}"
        )));
    }
    // The failed mt76x2u probe leaves 0x0001 on the original adapter.
    // The stock loader can also have its clock enabled (0x1001).
    if !matches!(idle_patch_clock(bus)?, 1 | 0x1001) {
        return Err(io::Error::other("unexpected clock after receiver probe"));
    }
    unlock_patch(bus)
}

pub(crate) fn recover_unbound(adapter: &crate::usb::Adapter) -> io::Result<bool> {
    if adapter.driver.is_some()
        || !matches!(adapter.pid.as_str(), "02e6" | "02fe")
        || !Path::new("/sys/bus/usb/drivers/mt76x2u").is_dir()
    {
        return Ok(false);
    }
    let descriptors = ram::descriptors::Descriptors::read(adapter)?;
    // A concurrent probe or another application wins. Never detach an owner.
    let usb = crate::usb::Usb::open(adapter, false)?;
    let bus = Port(&usb);
    descriptors.verify(bus)?;
    if !warm_probe(bus, &adapter.pid)? {
        return Ok(false);
    }
    eprintln!(
        "Released a stale ROM patch lock on {}. Requesting a new Linux probe.",
        adapter.port
    );
    usb.rebind();
    Ok(true)
}

// Register reads can work while the device is still presenting a
// SuperSpeed endpoint-zero size on a high-speed USB link. Linux resets
// the device during probe and rejects that descriptor.
fn check_descriptor(receiver: Receiver, cached: &[u8; 18], live: &[u8; 18]) -> io::Result<()> {
    let product = if receiver.slim() { 0xfe } else { 0xe6 };
    if live[..2] != [18, 1]
        || live[7] != 64
        || live[8..12] != [0x5e, 4, product, 2]
        || live != cached
    {
        return Err(io::Error::other(
            "receiver USB descriptor changed, skipping rebind",
        ));
    }
    Ok(())
}

fn verify_descriptor(
    bus: Port<'_>,
    adapter: &crate::usb::Adapter,
    receiver: Receiver,
) -> io::Result<()> {
    use std::io::Read;
    let mut cached = [0; 18];
    std::fs::File::open(adapter.sysfs().join("descriptors"))?.read_exact(&mut cached)?;
    let mut live = [0; 18];
    bus.0.control(0x80, 6, 0x0100, 0, &mut live)?;
    check_descriptor(receiver, &cached, &live)?;
    wake_trace!("USB device descriptor matches the high-speed receiver.");
    Ok(())
}

#[test]
fn wake_handoff_limits_revisions_by_model() {
    for (pid, revision, expected) in [
        ("02e6", 0x76320044, Receiver::Original),
        ("02fe", 0x76320044, Receiver::Slim7632),
        ("02fe", 0x76120044, Receiver::Slim7612),
    ] {
        let receiver = Receiver::detect(pid, revision).unwrap();
        assert_eq!(receiver, expected);
        assert_eq!(receiver.revision(), revision);
        assert_eq!(receiver.slim(), pid == "02fe");
    }
    for (pid, revision) in [
        ("02e6", 0x76120044),
        ("02fe", 0x76320043),
        ("02fe", 0x76120045),
        ("02fe", u32::MAX),
        ("02f9", 0x76320044),
        ("091e", 0x76120044),
    ] {
        assert!(Receiver::detect(pid, revision).is_err());
    }
}

#[test]
fn wake_handoff_requires_unchanged_high_speed_descriptor_before_rebind() {
    for receiver in [Receiver::Original, Receiver::Slim7632, Receiver::Slim7612] {
        let mut cached = [0; 18];
        cached[..2].copy_from_slice(&[18, 1]);
        let product = if receiver.slim() { 0xfe } else { 0xe6 };
        cached[7..12].copy_from_slice(&[64, 0x5e, 4, product, 2]);
        check_descriptor(receiver, &cached, &cached).unwrap();
        for index in 0..18 {
            let mut bad = cached;
            bad[index] ^= 1;
            assert!(check_descriptor(receiver, &cached, &bad).is_err());
        }
        let other_product = if receiver.slim() { 0xe6 } else { 0xfe };
        for (index, value) in [(7, 9), (10, other_product)] {
            let mut bad = cached;
            bad[index] = value;
            assert!(check_descriptor(receiver, &bad, &bad).is_err());
        }
    }
}

pub(crate) fn supported(adapter: &crate::usb::Adapter) -> bool {
    matches!(adapter.pid.as_str(), "02e6" | "02fe")
        && adapter.driver.as_deref() == Some("mt76x2u")
        && ram::descriptors::Descriptors::read(adapter).is_ok()
}

fn valid_profile(mac: crate::wire::Mac, peers: &[[u8; 6]]) -> bool {
    let usable = |a: &[u8; 6]| a[0] & 1 == 0 && *a != [0; 6];
    usable(&mac)
        && (1..=16).contains(&peers.len())
        && peers
            .iter()
            .enumerate()
            .all(|(i, addr)| usable(addr) && *addr != mac && !peers[..i].contains(addr))
}

impl Beacon {
    fn closed(&self, mac: crate::wire::Mac, channel: u8) -> bool {
        self.mac_ctrl == 12
            && self.bypass & 0xffff == 0xff7f
            && self.beacon_time & 0x1fffff == 0x1f0640
            && self.slot[0] == 8
            && self.slot[4..8] == [2, 255, 62, 0]
            && self.slot[20..76] == crate::wire::beacon_frame(mac, channel, false)
            && self.slot[76..82] == [5, 4, 0, 1, 0, 0]
    }
}

pub(crate) fn sleep(
    adapter: &crate::usb::Adapter,
    active: &std::fs::File,
    stop: &AtomicBool,
    mac: crate::wire::Mac,
    channel: u8,
    peers: &[[u8; 6]],
) -> io::Result<()> {
    if !supported(adapter) || !valid_profile(mac, peers) {
        return Err(io::Error::other(
            "unsupported receiver or invalid controller profile",
        ));
    }
    // mt76 occasionally corrects clock drift for one beacon interval.
    // Wait for a full, closed slot before taking ownership of the device.
    let deadline = std::time::Instant::now() + Duration::from_millis(250);
    let (revision, before) = loop {
        let (revision, sample) = adapter.wake_beacon()?;
        if sample.closed(mac, channel) {
            break (revision, sample);
        }
        if std::time::Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
            return Err(io::Error::other(
                "no matching closed beacon, leaving Linux in control",
            ));
        }
        thread::sleep(Duration::from_millis(25));
    };
    run(
        adapter,
        revision,
        &before,
        peers,
        Stage::Image(ImageMode::Continuous),
        stop,
        active,
    )
    .inspect_err(|_| {
        if let Ok(Some(current)) = crate::usb::adapter_at(&adapter.sysfs())
            && current.node == adapter.node
            && current.driver.is_none()
        {
            eprintln!(
                "Linux could not reclaim the receiver on {}. Unplug and reconnect it.",
                adapter.port
            );
        }
    })
}

// Returning the stock loader to Linux requires one verified reset even
// when sleep was canceled. Only an intact, idle receiver may take this
// path. Once an upload starts the stock return path no longer applies.
pub(super) struct StockLoader<'a> {
    pub(super) image: io::Result<ram::Handoff<'a>>,
}

pub(super) fn prepare_image<'a>(
    bus: Port<'_>,
    receiver: Receiver,
    before: &Beacon,
    plan: io::Result<ram::rx::Plan<'a>>,
    check_active: impl Fn() -> io::Result<()>,
    wait: impl FnOnce(),
) -> io::Result<StockLoader<'a>> {
    let checked = |plan| check_active().map(|()| plan);
    let plan = plan.and_then(checked);
    if let Err(e) = &plan {
        eprintln!(
            "Wake preparation failed ({e}). Checking the stock receiver for return to Linux."
        );
        boot_state(bus, "Before reset")?;
    }
    check_reset(bus, receiver, before, wait)?;
    let plan = plan.and_then(checked);
    let receive_only = plan.as_ref().is_ok_and(|plan| !plan.kind.wake_controls());
    let image = plan.and_then(|plan| ram::Handoff::prepare(bus, receiver, before, Some(plan)));
    if receive_only {
        // The receive-only lab stage deliberately leaves the driver detached.
        let ready = image?;
        check_active()?;
        return Ok(StockLoader { image: Ok(ready) });
    }
    if image.is_err() {
        // A failed preflight may itself indicate a changed radio or USB
        // link. Prove the loader is intact independently of wake support.
        ram::check_loader(bus, receiver, before)?;
    }
    boot_state(bus, "Stock loader")?;
    release_patch_lock(bus, receiver)?;
    // Sleep may have been cancelled during the last control transfers.
    let image = image.and_then(|ready| check_active().map(|()| ready));
    Ok(StockLoader { image })
}

pub(crate) fn run(
    adapter: &crate::usb::Adapter,
    revision: u32,
    before: &Beacon,
    peers: &[[u8; 6]],
    stage: Stage,
    stop: &AtomicBool,
    active: &std::fs::File,
) -> io::Result<()> {
    let receiver = Receiver::detect(&adapter.pid, revision)?;
    if adapter.driver.as_deref() != Some("mt76x2u") {
        return Err(io::Error::other("expected Xbox adapter on mt76x2u"));
    }
    let sleeping = stage.system_sleep();
    let check_active = || -> io::Result<()> {
        if stop.load(Ordering::Relaxed) || Path::new(crate::power::SLEEP).try_exists()? != sleeping
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        Ok(())
    };
    let system = sleeping
        .then(|| ram::suspend::SystemWake::open(&adapter.sysfs()))
        .transpose()?;
    #[cfg(xax_wake_ram)]
    if matches!(stage, Stage::Image(ImageMode::PortWake)) {
        ram::suspend::preflight(&adapter.sysfs())?;
    }
    let descriptors = ram::descriptors::Descriptors::read(adapter)?;
    check_active()?;
    wake_trace!(
        "Detaching mt76x2u on {} for the receiver handoff.",
        adapter.port
    );
    let usb = crate::usb::Usb::open(adapter, true)?;
    let bus = Port(&usb);
    let observed = observe(&usb, before, || thread::sleep(Duration::from_millis(350)));
    let wait = || thread::sleep(Duration::from_millis(50));
    let result = if let Some(kind) = stage.image() {
        let plan =
            observed.and_then(|()| ram::rx::Plan::capture(bus, receiver, before, peers, kind));
        let loader = prepare_image(bus, receiver, before, plan, check_active, wait)?;
        let image = match loader.image {
            Ok(ready) => ready,
            Err(e) => return rebind(usb, adapter, receiver).and(Err(e)),
        };
        image.start(bus, &descriptors)?;
        let outcome = match kind {
            #[cfg(xax_wake_ram)]
            ImageMode::Receive => return ram::rx::listen(bus, stop),
            #[cfg(xax_wake_ram)]
            ImageMode::PortWake => ram::suspend::controller(&usb, &adapter.sysfs(), stop),
            #[cfg(xax_wake_ram)]
            ImageMode::Return => Ok(()),
            _ => system
                .ok_or_else(|| io::Error::other("missing USB wake policy"))?
                .run(&usb, active, stop, kind == ImageMode::Continuous),
        };
        // Even after a missed association or a manual resume, return the
        // same USB device to Linux before reporting the outcome.
        if let Err(e) = &outcome {
            eprintln!("Wake check failed ({e}). Checking for a safe return to Linux.");
        }
        ram::prepare_rebind(bus, &descriptors)?;
        outcome
    } else {
        observed?;
        #[cfg(xax_wake_lab)]
        if matches!(stage, Stage::Detach) {
            return Ok(());
        }
        #[cfg(xax_wake_lab)]
        if matches!(stage, Stage::Rebind) {
            boot_state(bus, "Before reset")?;
        }
        check_active()?;
        check_reset(bus, receiver, before, wait)?;
        #[cfg(xax_wake_lab)]
        if matches!(stage, Stage::Reset) {
            return Ok(());
        }
        #[cfg(xax_wake_ram)]
        if matches!(stage, Stage::Ram) {
            check_active()?;
            return ram::Handoff::prepare(bus, receiver, before, None)?.start(bus, &descriptors);
        }
        boot_state(bus, "After reset")?;
        release_patch_lock(bus, receiver)?;
        Ok(())
    };
    rebind(usb, adapter, receiver).and(result)
}

fn rebind(
    usb: crate::usb::Usb,
    adapter: &crate::usb::Adapter,
    receiver: Receiver,
) -> io::Result<()> {
    let bus = Port(&usb);
    verify_descriptor(bus, adapter, receiver)?;
    wake_trace!("Asking Linux to reclaim this Xbox adapter. Unplug if stalled for ten seconds.");
    usb.rebind();
    // The adapter verifies driver, node, parent USB interface
    // and the new station's radio. A physical replug invalidates the test.
    let (name, index) = adapter.station()?;
    wake_trace!("Linux reclaimed the same receiver on {name} (interface {index}).");
    Ok(())
}

#[test]
fn continuous_wake_needs_a_closed_beacon_and_only_saved_peers() {
    use crate::wire;
    let mac = wire::tests::AP;
    let peer = [2, 1, 2, 3, 4, 5];
    assert!(valid_profile(mac, &[peer]));
    assert!(!valid_profile(mac, &[]));
    assert!(!valid_profile(mac, &[peer, peer]));
    for bad in [mac, [0; 6], [255; 6], [1; 6]] {
        assert!(!valid_profile(mac, &[bad]));
    }
    let mut beacon = Beacon {
        mac_ctrl: 12,
        bypass: 0xff7f,
        beacon_time: 0x1f0640,
        slot: [0; 84],
    };
    beacon.slot[..20].copy_from_slice(&wire::txwi(255, 62, true));
    beacon.slot[20..76].copy_from_slice(&wire::beacon_frame(mac, 44, false));
    beacon.slot[76..82].copy_from_slice(&[5, 4, 0, 1, 0, 0]);
    assert!(beacon.closed(mac, 44));
    assert!(!beacon.closed(peer, 44));
    assert!(!beacon.closed(mac, 36));
    for i in [0, 4, 5, 6, 7].into_iter().chain(20..82) {
        beacon.slot[i] ^= 1;
        assert!(!beacon.closed(mac, 44));
        beacon.slot[i] ^= 1;
    }
    beacon.slot[20..76].copy_from_slice(&wire::beacon_frame(mac, 44, true));
    assert!(!beacon.closed(mac, 44));
    assert_eq!(ImageMode::Continuous.flags(), 64);
}
