// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Hardware-free USB tests for the slim adapter (045e:02fe).
use super::*;
use handoff::Receiver;
use std::{
    collections::BTreeMap,
    sync::{Mutex, mpsc},
    thread,
};

const PEER: Mac = [0x02, 1, 2, 3, 4, 5];
const ADAPTER: Mac = [0x62, 0x45, 0xbd, 1, 0xe7, 0x81];

fn incoming(slot: u8, kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = wire::tests::incoming(slot, PEER, kind, payload, false);
    packet[2..4].copy_from_slice(&[0xc0, 0x4a]);
    packet[40..46].copy_from_slice(&ADAPTER);
    packet[52..58].copy_from_slice(&ADAPTER);
    packet
}

fn announce() -> Vec<u8> {
    let mut hello = [0; 28];
    hello[..6].copy_from_slice(&PEER);
    hello[8..10].copy_from_slice(&0x045eu16.to_le_bytes());
    hello[10..12].copy_from_slice(&0x0b00u16.to_le_bytes());
    hello[12] = 4;
    hello[14] = 8;
    incoming(
        1,
        0x1188,
        &crate::gip::packet(2, crate::gip::SYSTEM, 1, &hello),
    )
}

fn identifies_peer(p: &[u8]) -> bool {
    p.len() == 68
        && p[32..34] == [0x88, 2]
        && p[36..42] == PEER
        && p[42..48] == ADAPTER
        && p[60..64] == [4, 0x20, 1, 0]
}

// Section lengths and DMA destinations from the Windows trace. The generated
// bytes distinguish instructions, data and vectors without bundling firmware.
fn firmware() -> Vec<u8> {
    let mut image = vec![0; 32];
    image[..4].copy_from_slice(&61456u32.to_le_bytes());
    image[4..8].copy_from_slice(&9132u32.to_le_bytes());
    image.extend((0..70588).map(|i| (i % 251) as u8));
    image
}

#[derive(Default)]
struct State {
    registers: BTreeMap<(u8, u16), u32>,
    mac_writes: Vec<(u16, u32)>,
    factory: BTreeMap<u32, u32>,
    uploads: Vec<(u32, Vec<u8>)>,
    starts: usize,
    return_requested: bool,
    return_error: Option<i32>,
    short_at: Option<u32>,
    bulk_timeouts: usize,
    timeout_after_uploads: usize,
    usb_resets: usize,
    firmware_resets: usize,
    retain_firmware_on_reset: bool,
}

struct Adapter {
    state: Mutex<State>,
    rx: [Mutex<mpsc::Receiver<Vec<u8>>>; 2],
    tx: mpsc::Sender<Vec<u8>>,
}

struct HostTraffic {
    wlan: mpsc::Sender<Vec<u8>>,
    events: mpsc::Sender<Vec<u8>>,
    writes: mpsc::Receiver<Vec<u8>>,
}

fn adapter() -> (Adapter, HostTraffic) {
    let (wlan, data) = mpsc::channel();
    let (events, commands) = mpsc::channel();
    let (tx, writes) = mpsc::channel();
    let usb = Adapter {
        state: Mutex::default(),
        rx: [Mutex::new(data), Mutex::new(commands)],
        tx,
    };
    (
        usb,
        HostTraffic {
            wlan,
            events,
            writes,
        },
    )
}

impl Transfers for Adapter {
    fn stats(&self) -> crate::usb::Stats {
        crate::usb::Stats {
            resets: self.state.lock().unwrap().usb_resets as u64,
            ..Default::default()
        }
    }

    fn reset(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.usb_resets += 1;
        if !state.retain_firmware_on_reset {
            state.registers.clear();
        }
        Ok(())
    }

    fn control(&self, kind: u8, req: u8, value: u16, reg: u16, data: &mut [u8]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        match (kind, req, value) {
            (0x80, 6, _) => {
                assert!(state.return_requested);
                let offset = match (value, reg) {
                    (0x100, 0) => 0,
                    (0x200, 0) => 18,
                    (0xf00, 0) => 92,
                    (0x300, 0) => 104,
                    (0x303, 0x409) => 108,
                    _ => panic!("unexpected USB descriptor"),
                };
                let descriptors = &state.uploads[1].1[612..];
                data.copy_from_slice(&descriptors[offset..offset + data.len()]);
            }
            (0xc0, 0x58, 0x190a | 0x62b5) => {
                assert_eq!((reg, data.len(), state.starts), (0x4158, 16, 1));
                assert!(matches!(
                    state.uploads[1].1[228..232],
                    [4 | 8 | 16 | 32 | 64, 0, 0, 0]
                ));
                let frame = if value == 0x190a { 110u32 } else { 160u32 };
                let tsf = state.registers[&(6, 0x111c)].wrapping_add(frame * 1000);
                data[..4].copy_from_slice(b"XAX\x02");
                data[6..8].copy_from_slice(&value.to_le_bytes());
                data[8..12].copy_from_slice(&frame.to_le_bytes());
                data[12..].copy_from_slice(&tsf.to_le_bytes());
            }
            (0xc0, 0x5a, 0x524f) => {
                assert_eq!((reg, data.len(), state.starts), (0x4158, 16, 1));
                assert!(matches!(state.uploads[1].1[228], 32 | 64));
                data.copy_from_slice(
                    [0x06584158u32, 1, 0x6801, 0x100]
                        .map(u32::to_le_bytes)
                        .as_flattened(),
                );
            }
            (0x40, 0x5a, 0x5253) => {
                assert_eq!((reg, data.len(), state.starts), (0x4158, 0, 1));
                assert!(matches!(state.uploads[1].1[228], 32 | 64));
                assert_eq!(state.registers[&(6, 0x1004)], 0);
                assert!(!state.return_requested, "return command repeated");
                state.return_requested = true;
                state.registers.insert((6, 0x730), 0);
                state.registers.insert((0x46, 0x230), 0);
                if let Some(errno) = state.return_error {
                    return Err(io::Error::from_raw_os_error(errno));
                }
            }
            #[cfg(xax_wake_ram)]
            (0xc0, 0x59, 1 | 2 | u16::MAX) => {
                assert_eq!((reg, data.len(), state.starts), (0x4158, 16, 1));
                assert_eq!(state.uploads[1].1[228..232], 8u32.to_le_bytes());
                data[..4].copy_from_slice(b"XAX\x03");
                data[6..8].copy_from_slice(&value.to_le_bytes());
                if value == 1 {
                    data[4] = 1;
                } else {
                    data[4] = 2;
                    data[8..].copy_from_slice(&[2, 0, 1, 0, 3, 0, 70, 0]);
                }
            }
            (0x40, 6 | 0x46, 0) => {
                let mut word = u32::from_le_bytes(data.try_into().unwrap());
                if req == 6 {
                    state.mac_writes.push((reg, word));
                }
                if (req, reg, word) == (6, 0x800, 1) && state.registers.get(&(6, reg)) == Some(&5) {
                    // Measured on a warm original receiver after upload.
                    word = 5;
                    state.registers.extend([
                        ((6, 0x804), 0xf6154f0f),
                        ((6, 0x80c), 0x03ff0233),
                        ((6, 0x810), 0x1fff),
                        ((6, 0x824), 0x60402c28),
                    ]);
                }
                if (req, reg) == (6, 0x24) {
                    word &= !(1 << 30); // eFuse read completed
                }
                state.registers.insert((req, reg), word);
            }
            (0xc0, 7 | 0x47, 0) => {
                let mut word = *state.registers.get(&(req - 1, reg)).unwrap_or(&0);
                if req == 7 && reg == 0x7bc {
                    assert_ne!(
                        state.registers.get(&(6, 0)),
                        Some(&0x76120044),
                        "reading the semaphore takes the lock on MT7612"
                    );
                    if word == 1 {
                        state.registers.insert((6, reg), 0);
                    }
                }
                if req == 7 && (0x28..0x38).contains(&reg) {
                    let window = (state.registers[&(6, 0x24)] >> 16) & 0x3f0;
                    let address = window + u32::from(reg - 0x28);
                    word = state
                        .factory
                        .get(&address)
                        .copied()
                        .unwrap_or(match address {
                            4 => 0x013a5d6c, // factory MAC 6c:5d:3a:01:e7:81
                            8 => 0x81e7,
                            0x68 => 0x0000_2600, // prefer channel 36
                            _ => 0,
                        });
                }
                data.copy_from_slice(&word.to_le_bytes());
            }
            (0x40, 1, 1) => {
                assert_eq!(reg, 0);
                assert!(data.is_empty());
                if state.firmware_resets == 0 {
                    assert!(state.uploads.is_empty());
                } else {
                    assert_eq!(state.usb_resets, 1);
                }
                state.firmware_resets += 1;
                if let Some(tsf) = state.registers.get_mut(&(6, 0x111c)) {
                    *tsf = tsf.wrapping_add(5_000);
                }
            }
            (0x40, 1, 0x12) => {
                assert_eq!(reg, 0);
                assert!(data.is_empty());
                let address = state.registers.get(&(0x46, 0x230)).copied().unwrap_or(0);
                let ready = if address == 0 { 1 } else { 1 << 31 };
                state.registers.insert((0x46, 0x230), ready);
                state.starts += 1;
            }
            _ => panic!("unexpected control transfer {kind:x}/{req:x}"),
        }
        Ok(())
    }

    fn receive(&self, ep: crate::usb::InputEndpoint, timeout_ms: u16) -> io::Result<Vec<u8>> {
        self.rx[usize::from(ep as u8 - 0x84)]
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_millis(timeout_ms.into()))
            .map_err(|e| match e {
                mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut.into(),
                mpsc::RecvTimeoutError::Disconnected => {
                    io::Error::from_raw_os_error(nix::libc::ENODEV)
                }
            })
    }

    fn bulk(&self, ep: u8, data: &mut [u8], _timeout: u32) -> io::Result<usize> {
        assert_eq!(ep, 4);
        {
            let mut state = self.state.lock().unwrap();
            if state.bulk_timeouts > 0 && state.uploads.len() >= state.timeout_after_uploads {
                state.bulk_timeouts -= 1;
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        let len = usize::from(u16::from_le_bytes([data[0], data[1]]));
        assert_eq!(len + 8, data.len());
        assert_eq!(&data[4 + len..], &[0; 4]);
        if data[2..4] == [0, 0x10] {
            let mut state = self.state.lock().unwrap();
            let addr = state.registers[&(0x46, 0x230)];
            if state.short_at == Some(addr) {
                return Ok(data.len() - 4);
            }
            let count = state.registers[&(0x46, 0x234)];
            assert_eq!(count, (len as u32) << 16);
            state.uploads.push((addr, data[4..4 + len].to_vec()));
            state.registers.insert((0x46, 0x234), count | 0xc000_0000);
        } else {
            self.tx.send(data.to_vec()).unwrap();
        }
        Ok(data.len())
    }
}

#[test]
fn scan_programs_each_channel_and_prefers_the_first_strongest() -> io::Result<()> {
    let (usb, host) = adapter();
    let tuning = Tuning::scan(Port(&usb))?;
    assert_eq!(tuning.current(), 36);
    let commands: Vec<_> = host.writes.try_iter().collect();
    let switches: Vec<_> = commands
        .iter()
        .filter(|p| p[2..4] == [0xe0, 0x51])
        .map(|p| (p[4], p[20], p[21], p[22]))
        .collect();
    // Channel, band, calibrated power, scan flag.
    assert_eq!(
        switches,
        [
            (1, 0, 0, 1),
            (6, 0, 0, 1),
            (11, 0, 0, 1),
            (36, 1, 38, 1),
            (40, 1, 38, 0),
            (44, 1, 38, 1),
            (48, 1, 38, 0),
            (149, 2, 0, 1),
            (153, 2, 0, 0),
            (157, 2, 0, 1),
            (161, 2, 0, 0),
            (165, 2, 0, 0),
            (36, 1, 38, 1),
            (36, 1, 38, 0),
        ]
    );
    let candidates = commands.last().unwrap();
    let words: Vec<_> = candidates[4..candidates.len() - 4]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_le_bytes(*word))
        .collect();
    assert_eq!(
        words,
        [7, 1, 36, 11, 1, 6, 11, 40, 44, 48, 149, 153, 157, 161, 165]
    );
    Ok(())
}

#[test]
fn factory_calibration_uses_the_correct_band_and_subgroup() {
    let (usb, _host) = adapter();
    usb.state.lock().unwrap().factory.extend([
        (0x58, u32::from_le_bytes([20, 0x81, 0xc2, 0x43])),
        (0x68, u32::from_le_bytes([0, 45, 0xc5, 0x8a])),
        (0x7c, u32::from_le_bytes([0, 10, 0x94, 0xc3])),
    ]);
    let powers = Tuning::scan(Port(&usb)).unwrap().powers();
    assert_eq!(powers, [19, 22, 20, 47, 47, 35, 35, 0, 0, 13, 13, 13]);
}

#[test]
fn factory_trim_handles_unprogrammed_bytes_and_limits() -> io::Result<()> {
    let (usb, _) = adapter();
    let chip = Port(&usb);
    for (primary, fallback, adjustment, expected) in [
        (0, 0xff, 0xff, 20),
        (0xff, 31, 0x82, 29),
        (0x90, 31, 4, 20),
        (126, 0, 10, 127),
        (1, 0, 0x82, 0),
    ] {
        {
            let mut state = usb.state.lock().unwrap();
            state
                .factory
                .insert(0x9c, u32::from_le_bytes([0, 0, adjustment, primary]));
            state
                .factory
                .insert(0x38, u32::from_le_bytes([0, 0, fallback, 0]));
            state.registers.insert((0x46, 0x114), 0xdead_ffff);
        }
        calibration::trim(chip)?;
        assert_eq!(
            transport::Register::System(0x114).get(chip)?,
            0xdead_80ff | (expected << 8)
        );
    }
    Ok(())
}

#[test]
fn original_adapter_recovers_and_accepts_bonded_controller_after_usb_reset() -> io::Result<()> {
    let (usb, mut host) = adapter();
    let stop = AtomicBool::new(false);
    {
        let mut state = usb.state.lock().unwrap();
        state.registers.insert((0x46, 0x230), 1);
        state.bulk_timeouts = 3;
    }
    let mut radio = Radio::init(&usb, "02e6", None, &firmware(), &stop)?;
    assert_eq!(radio.usb_boot(), Some(UsbBoot::ColdUpload));
    {
        let state = usb.state.lock().unwrap();
        assert_eq!(state.usb_resets, 1);
        assert_eq!(state.starts, 4);
        assert_eq!(state.uploads.first().unwrap().0, loader::CODE);
    }
    check_bonded_reconnect(&usb, &mut host, &mut radio)
}

fn check_bonded_reconnect(
    usb: &Adapter,
    host: &mut HostTraffic,
    radio: &mut Radio,
) -> io::Result<()> {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let finished = &stop;
        let peer = host;
        scope.spawn(move || {
            peer.events.send(incoming(255, 0, &[])).unwrap();
            peer.events.send(announce()).unwrap();
            peer.until("identification after USB reset", identifies_peer);
            finished.store(true, Ordering::Relaxed);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let end = crate::session::run(
            usb,
            radio,
            crate::bonds::Bonds::fixture([PEER]),
            &stop,
            false,
            None,
            || std::time::Instant::now() >= deadline,
        )?;
        assert_eq!(end, crate::session::SessionEnd::Stopped);
        Ok(())
    })
}

#[test]
fn persistent_timeout_after_usb_reset_returns_to_supervisor() {
    let (usb, _host) = adapter();
    {
        let mut state = usb.state.lock().unwrap();
        state.registers.insert((0x46, 0x230), 1);
        state.retain_firmware_on_reset = true;
        state.bulk_timeouts = 7;
    }
    let result = Radio::init(&usb, "02e6", None, &firmware(), &AtomicBool::new(false));
    assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
    let state = usb.state.lock().unwrap();
    assert_eq!(state.usb_resets, 1);
    assert_eq!(state.starts, 6);
    assert!(state.uploads.is_empty());
}

#[test]
fn wifi_takeover_replaces_ready_firmware_once_then_allows_warm_boot() -> io::Result<()> {
    let image = firmware();
    let stop = AtomicBool::new(false);
    for pid in ["02e6", "02fe"] {
        let (usb, _host) = adapter();
        usb.state.lock().unwrap().registers.insert((0x46, 0x230), 3);
        let takeover = Radio::init(&usb, pid, Some("mt76x2u"), &image, &stop)?;
        assert_eq!(takeover.usb_boot(), Some(UsbBoot::Mt76x2uTakeover));
        let warm = Radio::init(&usb, pid, None, &image, &stop)?;
        assert_eq!(warm.usb_boot(), Some(UsbBoot::Resident));
        let state = usb.state.lock().unwrap();
        assert_eq!(state.firmware_resets, 1);
        assert_eq!(state.usb_resets, 0);
        assert_eq!(state.starts, 2);
        assert_eq!(state.uploads.len(), if pid == "02fe" { 7 } else { 6 });
    }
    Ok(())
}

#[test]
fn wifi_takeover_recovers_once_from_a_stalled_transfer() -> io::Result<()> {
    for (pid, completed, timeouts) in [("02e6", 0, 1), ("02fe", 2, 1), ("02e6", 0, 2)] {
        let (usb, mut host) = adapter();
        {
            let mut state = usb.state.lock().unwrap();
            state.timeout_after_uploads = completed;
            state.bulk_timeouts = timeouts;
            state.retain_firmware_on_reset = true;
        }
        let result = Radio::init(
            &usb,
            pid,
            Some("mt76x2u"),
            &firmware(),
            &AtomicBool::new(false),
        );
        let state = usb.state.lock().unwrap();
        assert_eq!(state.usb_resets, 1);
        assert_eq!(state.firmware_resets, 2);
        if timeouts == 1 {
            let mut radio = result?;
            // A partial transfer must restart at the first instruction.
            let retry = &state.uploads[completed..];
            assert_eq!(retry.len(), if pid == "02fe" { 7 } else { 6 });
            assert_eq!(retry[0].0, if pid == "02fe" { 0x80040 } else { 0x80000 });
            assert_eq!(state.starts, 1);
            drop(state);
            check_bonded_reconnect(&usb, &mut host, &mut radio)?;
        } else {
            assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::TimedOut));
            assert_eq!(state.starts, 0);
        }
    }
    Ok(())
}

#[test]
fn interrupted_wifi_takeover_never_warm_starts_partial_original_firmware() -> io::Result<()> {
    let (usb, _host) = adapter();
    let image = firmware();
    let stop = AtomicBool::new(false);
    usb.state.lock().unwrap().short_at = Some(0x110800);
    assert!(Radio::init(&usb, "02e6", Some("mt76x2u"), &image, &stop).is_err());
    {
        let mut state = usb.state.lock().unwrap();
        assert_eq!(state.starts, 0);
        assert_eq!(state.usb_resets, 0);
        state.short_at = None;
        state.uploads.clear();
    }
    Radio::init(&usb, "02e6", None, &image, &stop)?;
    let state = usb.state.lock().unwrap();
    assert_eq!(state.uploads.len(), 6);
    assert_eq!(state.uploads[0].0, loader::CODE);
    Ok(())
}

#[test]
fn interrupted_cold_upload_restarts_and_warm_boot_skips_dma() -> io::Result<()> {
    let (usb, _host) = adapter();
    let image = firmware();
    let stop = AtomicBool::new(false);
    for (destination, completed) in [(0x83840, 1), (0x110800, 5)] {
        usb.state.lock().unwrap().short_at = Some(destination);
        assert!(Radio::init(&usb, "02fe", None, &image, &stop).is_err());
        let mut state = usb.state.lock().unwrap();
        assert_eq!(state.starts, 0);
        assert_eq!(state.uploads.len(), completed);
        state.uploads.clear(); // clear the log, keep the simulated registers
    }
    usb.state.lock().unwrap().short_at = None;

    let radio = Radio::init(&usb, "02fe", None, &image, &stop)?;
    assert_eq!(radio.mac, [0x62, 0x45, 0xbd, 1, 0xe7, 0x81]);
    assert_eq!(radio.tuning.current(), 36);
    {
        let state = usb.state.lock().unwrap();
        let expected = [
            (0x80040, 64, 14336),
            (0x83840, 14400, 14336),
            (0x87040, 28736, 14336),
            (0x8a840, 43072, 14336),
            (0x8e040, 57408, 4048),
            (0x110800, 61456, 9132),
            (0x80000, 0, 64),
        ];
        assert_eq!(state.uploads.len(), expected.len());
        for ((address, bytes), (dest, offset, len)) in state.uploads.iter().zip(expected) {
            assert_eq!(*address, dest);
            assert_eq!(bytes, &image[32 + offset..32 + offset + len]);
        }
    }
    let warm = Radio::init(&usb, "02fe", Some("xone-dongle"), &image, &stop)?;
    assert_eq!(warm.usb_boot(), Some(UsbBoot::XoneResident));
    let state = usb.state.lock().unwrap();
    assert_eq!(state.usb_resets, 0);
    assert_eq!(state.starts, 2);
    assert_eq!(state.uploads.len(), 7);
    Ok(())
}

#[test]
fn other_receivers_keep_contiguous_instructions_and_slim_rejects_short_vectors() -> io::Result<()> {
    for pid in ["02e6", "02f9", "091e"] {
        let (usb, _host) = adapter();
        loader::Image {
            code: &[3; 128],
            data: &[9; 4],
            slim: pid == "02fe",
        }
        .upload(Port(&usb))?;
        assert_eq!(
            usb.state.lock().unwrap().uploads,
            [(0x80000, vec![3; 128]), (0x110800, vec![9; 4])]
        );
    }
    let (usb, _host) = adapter();
    assert!(
        loader::Image {
            code: &[0; 63],
            data: &[0; 4],
            slim: true
        }
        .upload(Port(&usb))
        .is_err()
    );
    assert!(usb.state.lock().unwrap().registers.is_empty());
    Ok(())
}

#[test]
fn slim_supports_linux_wifi_and_has_a_distinct_direct_usb_pin() -> io::Result<()> {
    use std::{fs, path::Path};
    let path = std::env::temp_dir().join(format!("xax-slim-sysfs-{}", std::process::id()));
    fs::create_dir(&path)?;
    for (name, value) in [
        ("idVendor", "045e"),
        ("idProduct", "02fe"),
        ("busnum", "3"),
        ("devnum", "12"),
    ] {
        fs::write(path.join(name), value)?;
    }
    let adapter = crate::usb::adapter_at(&path)?.unwrap();
    fs::remove_dir_all(path)?;
    assert_eq!(adapter.node, Path::new("/dev/bus/usb/003/012"));
    assert!(adapter.supports_wifi());
    assert_eq!(
        crate::firmware::product(
            "48084d9fa53b9bb04358f3bb127b7495dc8f7bb0b3ca1437bd24ef2b6eabdf66"
        ),
        Some("02fe")
    );
    Ok(())
}

// Zero-based positions of vendor writes in the hash-pinned slim recording.
const PACKETS: [usize; 65] = [
    237, 239, 241, 243, 245, 247, 249, 251, 253, 255, 257, 259, 261, 263, 265, 267, 269, 271, 273,
    275, 277, 279, 281, 283, 285, 287, 289, 291, 297, 299, 301, 303, 305, 307, 309, 311, 317, 319,
    321, 331, 335, 337, 339, 341, 343, 345, 347, 349, 351, 353, 355, 357, 359, 361, 363, 365, 881,
    893, 897, 1415, 1849, 1875, 1879, 1917, 1943,
];

#[test]
fn windows_register_indices_are_in_packet_order() {
    assert!(PACKETS.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn startup_writes_follow_windows_packet_order() -> io::Result<()> {
    let (usb, _host) = adapter();
    prepare_link(Port(&usb))?;
    let state = usb.state.lock().unwrap();
    // Pin the actual ordered address/value stream independently of MAC_DEFAULTS.
    let writes: Vec<_> = state
        .mac_writes
        .iter()
        .take_while(|(reg, _)| *reg != 0x24)
        .collect();
    assert_eq!(writes.len(), PACKETS.len());
    let mut digest = openssl::sha::Sha256::new();
    for &(address, value) in writes {
        digest.update(&address.to_le_bytes());
        digest.update(&value.to_le_bytes());
    }
    assert_eq!(
        crate::hex(&digest.finish()),
        "24cdaa7cf0dd84780d2c27734d20de5d49460413ed7be3ad19d208656dc1efd5"
    );
    Ok(())
}

#[test]
#[ignore = "requires the slim Windows capture and its Microsoft firmware"]
fn compare_firmware_transfers_with_windows() -> io::Result<()> {
    use crate::usb::tests::{slim_capture, usb_packets};
    let capture = slim_capture()?;
    let packets = usb_packets(&capture);
    for (index, (address, value)) in PACKETS.into_iter().zip(MAC_DEFAULTS) {
        let write = packets[index];
        assert_eq!(&write[..4], &[0x40, 6, 0, 0]);
        assert_eq!(
            &write[4..6],
            address.to_le_bytes(),
            "address at packet {index}"
        );
        assert_eq!(&write[6..8], &[4, 0]);
        assert_eq!(&write[8..], value.to_le_bytes(), "value at packet {index}");
    }
    assert_eq!(&packets[57][8..12], &[0x5e, 0x04, 0xfe, 0x02]);
    for (index, expected) in [
        (
            2838,
            "2e94b08d198e6f8ddc805f6dd61d8d7e52f282fbbb4614475d10a2d7d16349da",
        ),
        (
            2916,
            "d768934b9c9af10d5c68be5e852a146dcd009a98069aa290168a68005d42ea1b",
        ),
        (
            2992,
            "ef898723e144450cd58cf13f5e336e243c3fe4e4fecbcb992ad93323560e2eb5",
        ),
        (
            3000,
            "1b4c9633c10d096b8fd1b55ef571b7559ea181188295d51cb3eeff9103abb8ae",
        ),
    ] {
        assert_eq!(
            crate::trust::fingerprint(packets[index]),
            expected,
            "packet {index}"
        );
    }
    let file = std::env::var_os("XAX_TEST_SLIM_FIRMWARE")
        .unwrap_or_else(|| "/usr/lib/firmware/xax/02fe.bin".into());
    let image = std::fs::read(file)?;
    let (code, data) = firmware_parts(&image)?;
    let (usb, _host) = adapter();
    loader::Image {
        code,
        data,
        slim: true,
    }
    .upload(Port(&usb))?;
    let state = usb.state.lock().unwrap();
    // In each group Windows sets the DMA address, sets the length, then
    // issues the bulk OUT. Packet indices count from zero.
    let records = [
        (136, 142),
        (148, 154),
        (160, 166),
        (172, 178),
        (184, 190),
        (194, 200),
        (204, 210),
    ];
    assert_eq!(state.uploads.len(), records.len());
    for ((addr, bytes), (setup, transfer)) in state.uploads.iter().zip(records) {
        assert_eq!(&packets[setup][8..], addr.to_le_bytes());
        let packet = packets[transfer];
        assert_eq!(
            &packet[..4],
            (0x1000_0000 | bytes.len() as u32).to_le_bytes()
        );
        assert_eq!(&packet[4..packet.len() - 4], bytes);
        assert_eq!(&packet[packet.len() - 4..], &[0; 4]);
    }
    Ok(())
}

impl HostTraffic {
    fn until(&self, description: &str, matches: impl Fn(&[u8]) -> bool) -> Vec<u8> {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let packet = self
                .writes
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or_else(|_| panic!("missing {description}"));
            if matches(&packet) {
                return packet;
            }
        }
    }

    fn led(&self, mode: u8) {
        self.until("LED command", |p| {
            p == [4, 0, 0, 0x51, mode, 0, 0, 0, 0, 0, 0, 0]
        });
    }
}

pub(crate) fn with_original_radio(
    test: impl FnOnce(&mut Radio, &mpsc::Receiver<Vec<u8>>) -> io::Result<()>,
) -> io::Result<()> {
    let (usb, host) = adapter();
    let mut radio = Radio::init(&usb, "02e6", None, &firmware(), &AtomicBool::new(false))?;
    test(&mut radio, &host.writes)
}

#[test]
fn rumble_read_failure_does_not_stop_the_adapter() -> io::Result<()> {
    let (usb, _host) = adapter();
    let stop = AtomicBool::new(false);
    let mut radio = Radio::init(&usb, "02e6", None, &firmware(), &stop)?;
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-session-{}", crate::hex(&salt)));
    let bonds = crate::bonds::Bonds::load(&dir, radio.mac)?;
    std::fs::remove_dir(&dir)?;
    std::fs::write(&dir, b"not a settings directory")?;
    let mut polls = 0;
    let result = crate::session::run(&usb, &mut radio, bonds, &stop, false, None, || {
        polls += 1;
        if polls == 2 {
            stop.store(true, Ordering::Relaxed);
        }
        false
    });
    std::fs::remove_file(dir)?;
    assert_eq!(result?, crate::session::SessionEnd::Stopped);
    Ok(())
}

#[test]
#[ignore = "requires Linux abstract Unix sockets"]
fn linux_status_follows_a_running_adapter_session() -> io::Result<()> {
    use crate::status::{self, State};
    let (usb, host) = adapter();
    let stop = AtomicBool::new(false);
    let mut radio = Radio::init(&usb, "02fe", None, &firmware(), &stop)?;
    let expected = (radio.mac, radio.channel());
    let port = format!("synthetic-{}", std::process::id());

    thread::scope(|scope| {
        let name = &port;
        let reader = scope.spawn(move || -> io::Result<()> {
            host.led(2);
            let initial = status::read(name)?;
            assert!(!initial.pairing && initial.devices.is_empty());
            let radio = crate::control_socket::request(
                crate::control_socket::adapter(name)?,
                "diagnostic-radio",
            );
            let sample = || {
                crate::control_socket::request(
                    crate::control_socket::adapter(name)?,
                    "diagnostic-sample",
                )
            };
            if nix::unistd::Uid::effective().is_root() {
                assert_eq!(serde_json::from_str::<(Mac, u8)>(&radio?)?, expected);
                let (filter, first): (Mac, serde_json::Value) = serde_json::from_str(&sample()?)?;
                assert_eq!(filter, expected.0);
                assert_eq!(first["channel"], expected.1);
                assert_eq!(first["boot"], "cold_upload");
                assert!(
                    first["scan_remaining_ms"]
                        .as_u64()
                        .is_some_and(|t| t > 0 && t <= 60000)
                );
                assert!(first["devices"].as_array().unwrap().is_empty());
            } else {
                assert!(radio.is_err());
                assert!(sample().is_err());
            }
            thread::scope(|scope| -> io::Result<()> {
                let waiter = scope.spawn(|| {
                    crate::control_socket::command(
                        crate::control_socket::adapter(name)?,
                        "pair --wait",
                    )
                });
                host.led(0);
                assert!(status::read(name)?.pairing);
                crate::control_socket::command(
                    crate::control_socket::adapter(name)?,
                    "pair --stop",
                )?;
                host.led(2);
                assert_eq!(
                    waiter.join().unwrap().unwrap_err().to_string(),
                    "Pairing cancelled."
                );
                assert_eq!(
                    status::read(name)?.pairing_feedback,
                    Some(status::PairingFeedback::Cancelled)
                );
                Ok(())
            })?;
            crate::control_socket::command(crate::control_socket::adapter(name)?, "pair")?;
            host.led(0);
            let pairing = status::read(name)?;
            assert!(pairing.pairing && (1..=60).contains(&pairing.pairing_seconds));
            host.events.send(incoming(255, 0, &[])).unwrap();
            let mut hello = announce();
            hello[5] |= 0x20;
            hello[16..18].copy_from_slice(&[0xc2, 0xcd]);
            host.events.send(hello).unwrap();
            host.until("GIP identify request", identifies_peer);
            let view = status::read(name)?;
            assert_eq!(view.connected, 0);
            let d = &view.devices[0];
            assert_eq!(d.slot, 1);
            assert_eq!(d.state, State::Identifying);
            assert_eq!(d.signal_dbm, Some(-51));
            assert_eq!(d.endpoint.product_id.as_deref(), Some("0b00"));
            assert_eq!(d.endpoint.firmware.as_deref(), Some("4.8.0.0"));
            if nix::unistd::Uid::effective().is_root() {
                let (_, evidence): (Mac, serde_json::Value) = serde_json::from_str(&sample()?)?;
                assert_eq!(evidence["devices"][0]["state"], "identifying");
                assert_eq!(evidence["devices"][0]["product"], 0x0b00);
                assert_eq!(
                    evidence["devices"][0]["version"],
                    serde_json::json!([4, 8, 0, 0])
                );
                assert!(evidence["devices"][0].get("name").is_none());
                assert!(evidence["devices"][0].get("control_id").is_none());
            }
            assert!(d.endpoint.battery.is_none());
            host.events
                .send(vec![4, 0, 0xe0, 0x4a, 1, 0, 0, 0, 4, 0, 0xe0, 0x4a])
                .unwrap();
            host.led(0);
            assert!(status::read(name)?.devices.is_empty());
            Ok(())
        });
        let end = crate::session::run(
            &usb,
            &mut radio,
            crate::bonds::Bonds::fixture([PEER]),
            &stop,
            false,
            Some(&port),
            || false,
        );
        reader.join().unwrap()?;
        assert!(crate::usb::disconnected(&end.unwrap_err()));
        assert!(status::read(&port).is_err());
        Ok(())
    })
}

#[test]
fn pair_associate_reconnect_and_exchange_gip_on_both_endpoints() -> io::Result<()> {
    // Both a fresh association and a bonded reconnect must request metadata.
    let (usb, host) = adapter();
    let stop = AtomicBool::new(false);
    let mut radio = Radio::init(&usb, "02fe", None, &firmware(), &stop)?;
    thread::scope(|scope| {
        scope.spawn(move || {
            host.led(2);
            host.events
                .send(vec![4, 0, 0x40, 0x4a, 0x30, 0, 0, 0, 4, 0, 0x40, 0x4a])
                .unwrap();
            host.led(0);
            host.events
                .send(incoming(255, 0x70, &[0x70, 1, 1]))
                .unwrap();
            host.until("pair response", |p| {
                p.get(48..59) == Some(&[0x70, 2, 0, 0x45, 0x55, 1, 15, 0x8f, 255, 0x87, 31])
            });
            host.led(2);
            for bonded in [false, true] {
                host.events.send(incoming(255, 0, &[])).unwrap();
                host.led(1);
                if bonded {
                    // Direct WLAN RX carries the same RXWI and MPDU.
                    let mut announce = announce();
                    announce[2..4].copy_from_slice(&[8, 0]);
                    host.wlan.send(announce).unwrap();
                } else {
                    host.events.send(announce()).unwrap();
                }
                host.until("GIP identify request", identifies_peer);
                host.events
                    .send(vec![4, 0, 0xe0, 0x4a, 1, 0, 0, 0, 4, 0, 0xe0, 0x4a])
                    .unwrap();
                host.led(2);
            }
            host.events
                .send(vec![4, 0, 0x40, 0x4a, 0x30, 0, 0, 0, 4, 0, 0x40, 0x4a])
                .unwrap();
            host.led(0);
            // Closing both endpoint queues simulates an unplug.
        });
        let error = crate::session::run(
            &usb,
            &mut radio,
            crate::bonds::Bonds::fixture([]),
            &stop,
            false,
            None,
            || false,
        )
        .unwrap_err();
        assert!(crate::usb::disconnected(&error));
    });
    Ok(())
}

#[test]
fn routes_keys_and_protected_rumble_to_eight_slots() -> io::Result<()> {
    let (usb, host) = adapter();
    let mut radio = Radio::init(&usb, "02fe", None, &firmware(), &AtomicBool::new(false))?;
    for id in 1..=8 {
        let peer = [0x7e, 1, 2, 3, 4, id];
        radio.associate(id, peer)?;
        assert!(radio.install_key(id, &[id; 16], 0).is_err());
        assert!(radio.install_key(id, &[id; 16], 1 << 48).is_err());
        radio.install_key(id, &[id; 16], 0x0605_0403_0201)?;
        let key_write = host.until("pairwise key write", |p| p.get(8..24) == Some(&[id; 16]));
        assert_eq!(
            &key_write[4..8],
            (0x418000 + 32 * u32::from(id)).to_le_bytes()
        );
        let iv = host.until("CCMP IV write", |p| {
            p.get(4..8) == Some(&(0x41a000 + 8 * u32::from(id)).to_le_bytes())
        });
        assert_eq!(&iv[8..16], &[1, 2, 0, 0x20, 3, 4, 5, 6]);
        radio.enable_encryption(id, peer)?;
        let confirmation = host.until("encryption confirmation", |p| {
            p.get(56..60) == Some(&[0x70, 0x10, 0, 0])
        });
        assert_eq!(confirmation[7], id - 1);
        assert_eq!(&confirmation[36..42], &peer);
    }
    for id in (1..=8).rev() {
        let peer = [0x7e, 1, 2, 3, 4, id];
        let command = crate::gip::packet(9, 0, id, &[0, 15, id, 0, 10, 20, 8, 0, 0]);
        radio.gip(id, peer, true, &command)?;
        let packet = host.until("protected QoS frame", |p| {
            p.get(32..34) == Some(&[0x88, 0x42])
        });
        assert_eq!((packet[7], packet[17]), (id - 1, id - 1));
        assert_eq!(&packet[36..42], &peer);
        assert_eq!(&packet[60..60 + command.len()], command);
        let audio = crate::gip::packet(0x60, 0x22, 1, &[id; 1536]);
        radio.gip(id, peer, true, &audio)?;
        let packet = host.until("headset playback on the audio queue", |p| {
            p.get(6) == Some(&2)
        });
        assert_eq!((packet[7], packet[17]), (id - 1, id - 1));
        assert_eq!(&packet[32..34], &[0x88, 0x42]);
        assert_eq!(&packet[36..42], &peer);
        assert_eq!(&packet[60..60 + audio.len()], audio);
        radio.remove(id)?;
        host.until("cleared pairwise key", |p| {
            p.get(4..8) == Some(&(0x418000 + 32 * u32::from(id)).to_le_bytes())
                && p.get(8..24) == Some(&[0; 16])
        });
    }
    radio.shutdown()?;
    host.led(2);
    host.until("radio power off", |p| {
        p == [4, 0, 0x40, 0x51, 0x30, 0, 0, 0, 0, 0, 0, 0]
    });
    Ok(())
}

#[test]
fn suspend_and_resume_with_and_without_wireless_wake() -> io::Result<()> {
    use crate::power;
    use std::fs::{self, File};
    let sysfs = std::env::temp_dir().join(format!("xax-slim-pm-{}", std::process::id()));
    fs::create_dir(&sysfs)?;
    fs::create_dir(sysfs.join("power"))?;
    let marker = sysfs.join("sleep");
    let (usb, mut host) = adapter();
    let stop = AtomicBool::new(false);
    let image = firmware();
    let mut radio = Radio::init(&usb, "02fe", None, &image, &stop)?;
    for wake in [true, false] {
        fs::write(
            sysfs.join("power/wakeup"),
            if wake { "enabled" } else { "disabled" },
        )?;
        let active = power::active_lock(&sysfs, &marker, &stop)?.unwrap();
        fs::create_dir(&marker)?;
        let end = crate::session::run(
            &usb,
            &mut radio,
            crate::bonds::Bonds::fixture([PEER]),
            &stop,
            false,
            None,
            || marker.is_dir(),
        )?;
        assert_eq!(end, crate::session::SessionEnd::Suspend);
        host.writes.try_iter().for_each(drop);
        thread::scope(|scope| -> io::Result<()> {
            scope.spawn(|| {
                let barrier = File::open(&sysfs).unwrap();
                barrier.lock().unwrap();
                fs::remove_dir(&marker).unwrap();
            });
            assert!(power::await_resume(&radio, active, &sysfs, &marker, &stop)?);
            Ok(())
        })?;
        let packets: Vec<_> = host.writes.try_iter().collect();
        let wow: Vec<_> = packets
            .iter()
            .filter(|p| p[2..4] == [0x80, 0x51])
            .map(|p| &p[4..12])
            .collect();
        if wake {
            assert_eq!(wow, [&[1, 0, 0, 0, 1, 36, 0, 0], &[3, 0, 0, 0, 1, 0, 0, 0]]);
            assert_eq!(usb.state.lock().unwrap().registers[&(6, 0x1004)], 0);
        } else {
            assert!(wow.is_empty());
            assert_eq!(
                packets.last().unwrap()[..8],
                [4, 0, 0x40, 0x51, 0x30, 0, 0, 0]
            );
            // Simulate the USB port losing firmware while the system sleeps.
            usb.state.lock().unwrap().registers.clear();
        }
        radio = Radio::init(&usb, "02fe", None, &image, &stop)?;
        host.until("route traffic back to firmware", |p| {
            p.get(..9) == Some(&[8, 0, 0x80, 0x51, 3, 0, 0, 0, 0])
        });
        host.until("disable wake listener", |p| {
            p.get(..10) == Some(&[8, 0, 0x80, 0x51, 1, 0, 0, 0, 0, 36])
        });
        assert_eq!(usb.state.lock().unwrap().registers[&(6, 0x1004)], 12);
        thread::scope(|scope| {
            let peer = &mut host;
            let finished = &stop;
            let reconnect = scope.spawn(move || {
                peer.events.send(incoming(255, 0, &[])).unwrap();
                peer.events.send(announce()).unwrap();
                peer.until("identification after resume", identifies_peer);
                finished.store(true, Ordering::Relaxed);
            });
            let start = std::time::Instant::now();
            let result = crate::session::run(
                &usb,
                &mut radio,
                crate::bonds::Bonds::fixture([PEER]),
                &stop,
                false,
                None,
                || start.elapsed() > Duration::from_secs(4),
            );
            reconnect.join().unwrap();
            assert_eq!(result.unwrap(), crate::session::SessionEnd::Stopped);
        });
        stop.store(false, Ordering::Relaxed);
    }
    fs::remove_dir_all(sysfs)
}

mod contract;

fn active_beacon() -> handoff::Beacon {
    handoff::Beacon {
        mac_ctrl: 12,
        bypass: 0xff7f,
        beacon_time: 0x1f0640,
        slot: [0; 84],
    }
}

#[cfg(xax_wake_lab)]
#[test]
fn wake_handoff_requires_a_live_beacon_and_stops_tx_even_on_failure() -> io::Result<()> {
    let before = active_beacon();
    for (mac, elapsed, count, change, ok) in [
        (12, 350_000, 3, false, true),
        (12, 350_000, 0, false, false),
        (12, 0, 3, false, false),
        (12, 350_000, 3, true, false),
        (0, 0, 0, false, false),
        (u32::MAX, 0, 0, false, false),
    ] {
        let (usb, traffic) = adapter();
        let tsf = u32::MAX - 100;
        usb.state.lock().unwrap().registers.extend([
            ((6, 0x1004), mac),
            ((6, 0x108c), before.bypass),
            ((6, 0x1114), before.beacon_time),
            ((6, 0x111c), tsf),
        ]);
        let result = handoff::observe(&usb, &before, || {
            let mut state = usb.state.lock().unwrap();
            state
                .registers
                .insert((6, 0x111c), tsf.wrapping_add(elapsed));
            state.registers.insert((6, 0x170c), count << 16);
            state.registers.insert((6, 0xc000), change.into());
        });
        assert_eq!(result.is_ok(), ok);
        let state = usb.state.lock().unwrap();
        if mac == 12 {
            assert_eq!(state.mac_writes, [(0x1004, 0)]);
        } else {
            assert!(state.mac_writes.is_empty());
        }
        assert!(state.uploads.is_empty() && traffic.writes.try_recv().is_err());
        assert_eq!(
            (state.starts, state.usb_resets, state.firmware_resets),
            (0, 0, 0)
        );
    }
    Ok(())
}

#[test]
fn wake_handoff_reset_only_when_idle_and_never_restarts_the_radio() {
    let before = active_beacon();
    let start = u32::MAX - 100;
    // Change one register either before the reset or during its settling
    // interval. Only the unchanged silent radio with a cleared ready bit passes.
    for (reg, value, after, ok) in [
        (0, 0, false, false),
        (0x730, 0, false, false),
        (0x1004, 12, false, false),
        (0xc000, 1, false, false),
        (0x730, 0, true, true),
        (0x730, 3, true, false),
        (0x111c, start.wrapping_add(5_000), true, false),
        (0x1114, 0x640, true, false),
        (0xc050, 1, true, false),
        (0x1004, 12, true, false),
    ] {
        let (usb, traffic) = adapter();
        {
            let mut state = usb.state.lock().unwrap();
            state.registers.extend([
                ((6, 0), 0x76320044),
                ((6, 0x730), 3),
                ((6, 0x108c), before.bypass),
                ((6, 0x1114), before.beacon_time),
                ((6, 0x111c), start),
            ]);
            if !after {
                state.registers.insert((6, reg), value);
            }
        }
        let result = handoff::check_reset(Port(&usb), Receiver::Original, &before, || {
            let mut state = usb.state.lock().unwrap();
            assert!(after);
            state.registers.insert((6, 0x730), 0);
            state
                .registers
                .insert((6, 0x111c), start.wrapping_add(55_000));
            state.registers.insert((6, reg), value);
        });
        assert_eq!(result.is_ok(), ok, "register {reg:#06x}, {result:?}");
        let state = usb.state.lock().unwrap();
        assert_eq!(state.firmware_resets, usize::from(after));
        assert_eq!((state.starts, state.usb_resets), (0, 0));
        assert!(state.uploads.is_empty() && traffic.writes.try_recv().is_err());
        if after && reg == 0x1004 {
            assert_eq!(state.mac_writes, [(0x1004, 0)]);
        } else {
            assert!(state.mac_writes.is_empty());
        }
    }
}

fn quiet_adapter() -> (Adapter, HostTraffic, handoff::Beacon) {
    let (usb, traffic) = adapter();
    let mut before = active_beacon();
    before.slot[..8].copy_from_slice(&[8, 0, 0, 0x20, 2, 0xff, 62, 0]);
    before.slot[20..76].copy_from_slice(&wire::beacon_frame(ADAPTER, 36, false));
    before.slot[76..82].copy_from_slice(&[5, 4, 0, 1, 0, 0]);
    {
        let mut state = usb.state.lock().unwrap();
        state.registers.extend([
            ((6, 0), 0x76320044),
            ((6, 0x730), 0x801140fa),
            ((6, 0x1004), 0),
            ((6, 0x108c), before.bypass),
            ((6, 0x1114), before.beacon_time),
            ((6, 0x111c), u32::MAX - 50_000),
            ((0x46, 0x2800), 0x08000003),
            ((0x46, 0x2100), 0x60820040),
        ]);
        state.registers.extend([
            ((6, 0x404), 0x1efebcff),
            ((6, 0x800), 5),
            ((6, 0x804), 0x00154f0f),
            ((6, 0x808), 0x200),
            ((6, 0x80c), 0x03ff0223),
            ((6, 0x810), 0),
            ((6, 0x824), 0x60401c18),
            ((6, 0x9c4), 0x40000045),
            ((6, 0x132c), 2),
            ((6, 0x9b4), 2),
            ((0x46, 0x4404), 0x64f1),
            ((0x46, 0x4418), 0x3b7),
        ]);
        for (i, word) in before.slot.as_chunks::<4>().0.iter().enumerate() {
            state
                .registers
                .insert((6, 0xc000 + i as u16 * 4), u32::from_le_bytes(*word));
        }
    }
    (usb, traffic, before)
}

fn stock_adapter(receiver: Receiver) -> (Adapter, HostTraffic, handoff::Beacon) {
    let (usb, traffic, before) = quiet_adapter();
    usb.state.lock().unwrap().registers.extend([
        ((6, 0), receiver.revision()),
        ((6, 0x730), 1),
        (
            (6, 0x708),
            if receiver == Receiver::Slim7612 {
                1
            } else {
                0x1001
            },
        ),
        ((0x46, 0x200), 1),
        ((0x46, 0x204), 0x6801),
        ((0x46, 0x20c), 0x100),
    ]);
    (usb, traffic, before)
}

fn finish_reset(state: &mut State) {
    state.registers.insert((6, 0x730), 0);
    let tsf = state.registers.get_mut(&(6, 0x111c)).unwrap();
    *tsf = tsf.wrapping_add(50_000);
}

#[test]
fn wake_handoff_recovers_only_a_verified_stock_loader() -> io::Result<()> {
    use handoff::{ImageMode, Receiver::*};
    #[derive(PartialEq)]
    enum Stage {
        Capture,
        BeforeReset,
        AfterReset,
        BeforeUpload,
        WakePower,
        Ready,
    }
    use Stage::*;
    for (receiver, abort, corrupt) in [
        (Original, Capture, None),
        (Slim7632, BeforeReset, None),
        (Slim7612, AfterReset, None),
        (Original, BeforeUpload, None),
        (Slim7632, WakePower, None),
        (Slim7612, WakePower, None),
        (Original, Capture, Some(0xc000)),    // stale beacon
        (Original, AfterReset, Some(0x730)),  // MCU still running
        (Slim7632, BeforeReset, Some(0x708)), // no ROM patch
        (Original, Ready, Some(0x2100)),      // wrong endpoint zero
        (Slim7612, Ready, None),
    ] {
        let (usb, traffic, before) = stock_adapter(receiver);
        let bus = Port(&usb);
        {
            let mut state = usb.state.lock().unwrap();
            if abort == Capture {
                state.registers.insert((6, 0x804), 0);
            }
            if let Some(reg @ (0xc000 | 0x708)) = corrupt {
                state.registers.insert((6, reg), 0);
            }
        }
        let plan =
            loader::ram::rx::Plan::capture(bus, receiver, &before, &[PEER], ImageMode::Continuous);
        let prepared = handoff::prepare_image(
            bus,
            receiver,
            &before,
            plan,
            || {
                let state = usb.state.lock().unwrap();
                let after = state.firmware_resets != 0;
                if matches!((&abort, after), (AfterReset, true) | (BeforeReset, false))
                    || (abort == BeforeUpload && state.mac_writes.contains(&(0x7bc, 1)))
                {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            },
            || {
                let mut state = usb.state.lock().unwrap();
                finish_reset(&mut state);
                if corrupt == Some(0x730) {
                    state.registers.insert((6, 0x730), 1);
                }
                if abort == WakePower {
                    state.registers.insert((0x46, 0x4404), 0);
                }
                if corrupt == Some(0x2100) {
                    state.registers.insert((0x46, 0x2100), 9);
                }
            },
        );
        if corrupt.is_some() {
            assert!(prepared.is_err());
        } else {
            let plan = prepared?.image;
            assert_eq!(plan.is_ok(), abort == Ready);
            if let Err(e) = plan {
                assert_eq!(
                    e.kind() == io::ErrorKind::Interrupted,
                    !matches!(abort, Capture | WakePower)
                );
            }
        }
        let state = usb.state.lock().unwrap();
        assert_eq!(state.firmware_resets, usize::from(corrupt != Some(0xc000)));
        assert_eq!(
            state
                .mac_writes
                .iter()
                .filter(|&&write| write == (0x7bc, 1))
                .count(),
            usize::from(corrupt.is_none() && receiver != Slim7612)
        );
        assert_eq!((state.starts, state.usb_resets), (0, 0));
        assert!(state.uploads.is_empty() && traffic.writes.try_recv().is_err());
    }
    Ok(())
}

fn wake_identity(receiver: Receiver) -> io::Result<loader::ram::descriptors::Descriptors> {
    use super::loader::ram::descriptors;
    let (pid, product) = if receiver.slim() {
        ("02fe", 0xfe)
    } else {
        ("02e6", 0xe6)
    };
    descriptors::Descriptors::from_cached(pid, &descriptors::test_layout(product), "123456")
}

fn start_wake_image(
    usb: &Adapter,
    receiver: Receiver,
    before: &handoff::Beacon,
    original: &loader::ram::descriptors::Descriptors,
) -> io::Result<()> {
    let bus = Port(usb);
    let plan = loader::ram::rx::Plan::capture(
        bus,
        receiver,
        before,
        &[PEER],
        handoff::ImageMode::Continuous,
    );
    let loader = handoff::prepare_image(
        bus,
        receiver,
        before,
        plan,
        || Ok(()),
        || finish_reset(&mut usb.state.lock().unwrap()),
    )?;
    loader.image?.start(bus, original)
}

#[test]
fn wake_handoff_partial_transfer_never_starts_or_rebinds() -> io::Result<()> {
    for (receiver, section) in [
        (Receiver::Original, 0x110800),
        (Receiver::Slim7632, 0x80000),
    ] {
        let (usb, _traffic, before) = stock_adapter(receiver);
        usb.state.lock().unwrap().short_at = Some(section);
        let original = wake_identity(receiver)?;
        assert!(start_wake_image(&usb, receiver, &before, &original).is_err());
        let state = usb.state.lock().unwrap();
        assert_eq!(state.uploads.len(), if receiver.slim() { 2 } else { 1 });
        assert_eq!(
            (state.starts, state.firmware_resets, state.usb_resets),
            (0, 1, 0)
        );
        assert!(!state.return_requested);
    }
    Ok(())
}

#[test]
fn wake_handoff_continuous_upload_and_return_preserve_each_receiver() -> io::Result<()> {
    use super::loader::ram::{self, descriptors};
    for (pid, revision, product, lock) in [
        ("02e6", 0x76320044, 0xe6, true),
        ("02fe", 0x76320044, 0xfe, true),
        ("02fe", 0x76120044, 0xfe, false),
    ] {
        let receiver = Receiver::detect(pid, revision)?;
        let (usb, traffic, before) = stock_adapter(receiver);
        let bus = Port(&usb);
        let layout = descriptors::test_layout(product);
        let original = wake_identity(receiver)?;
        start_wake_image(&usb, receiver, &before, &original)?;
        ram::prepare_rebind(bus, &original)?;
        let mut state = usb.state.lock().unwrap();
        assert_eq!(state.starts, 1);
        assert_eq!(state.mac_writes.contains(&(0x7bc, 1)), lock);
        assert_eq!(state.uploads.len(), if pid == "02fe" { 3 } else { 2 });
        let code = ram::rx::CODE;
        if pid == "02fe" {
            assert_eq!(state.uploads[0].0, 0x80040);
            assert_eq!(state.uploads[0].1, &code[64..]);
            assert_eq!(state.uploads[2].0, 0x80000);
            assert_eq!(state.uploads[2].1, &code[..64]);
        } else {
            assert_eq!(state.uploads[0].0, 0x80000);
            assert_eq!(state.uploads[0].1, code);
        }
        assert_eq!(state.uploads[1].0, 0x110800);
        let data = &mut state.uploads[1].1;
        assert_eq!(data.len(), 736);
        assert_eq!(data[228], 64);
        assert_eq!(&data[516..522], &PEER);
        assert_eq!(&data[612..716], &layout);
        assert!(traffic.writes.try_recv().is_err());
        data[612 + 10] ^= 1;
        drop(state);
        assert!(original.verify(bus).is_err());
    }
    Ok(())
}

#[test]
fn wake_handoff_lost_return_ack_requires_the_complete_original_usb_identity() -> io::Result<()> {
    use super::loader::ram;
    use nix::libc::{EINTR, ENODEV, ETIMEDOUT};
    for (errno, changed) in [
        (ETIMEDOUT, false),
        (EINTR, false),
        (ETIMEDOUT, true),
        (ENODEV, false),
    ] {
        let (usb, _traffic, before) = stock_adapter(Receiver::Original);
        let original = wake_identity(Receiver::Original)?;
        start_wake_image(&usb, Receiver::Original, &before, &original)?;
        {
            let mut state = usb.state.lock().unwrap();
            state.return_error = Some(errno);
            if changed {
                state.uploads[1].1[612 + 110] ^= 1; // different serial
            }
        }
        let result = ram::prepare_rebind(Port(&usb), &original);
        assert_eq!(result.is_ok(), !changed && errno != ENODEV);
        let state = usb.state.lock().unwrap();
        assert!(state.return_requested);
        assert_eq!(
            (state.starts, state.firmware_resets, state.usb_resets),
            (1, 1, 0)
        );
    }
    Ok(())
}

#[cfg(xax_wake_ram)]
#[test]
fn wake_ram_upload_live_rx_requires_unchanged_linux_controls() -> io::Result<()> {
    use super::loader::ram::{self, rx::Plan};
    use handoff::ImageMode::*;
    for (change, kind) in [
        Some(0x404),
        Some(0x808),
        Some(0x810),
        Some(0x1008),
        Some(0x1010),
        Some(0x1314),
        Some(0x132c),
        Some(0x2004),
        None,
    ]
    .into_iter()
    .map(|reg| (reg, Receive))
    .chain([
        (None, PortWake),
        (None, SystemWake),
        (None, Continuous),
        (None, Return),
    ]) {
        let (usb, traffic, before) = quiet_adapter();
        let bus = Port(&usb);
        assert!(Plan::capture(bus, Receiver::Original, &before, &[], Receive).is_err());
        assert!(Plan::capture(bus, Receiver::Original, &before, &[PEER; 17], Receive).is_err());
        let plan = Plan::capture(bus, Receiver::Original, &before, &[PEER], kind)?;
        let original = wake_identity(Receiver::Original)?;
        if let Some(reg) = change {
            let value = if reg == 0x808 { u32::MAX } else { 7 };
            usb.state.lock().unwrap().registers.insert((6, reg), value);
            if matches!(reg, 0x404 | 0x808 | 0x810) {
                assert!(Plan::capture(bus, Receiver::Original, &before, &[PEER], Receive).is_err());
            }
            if reg == 0x810 {
                // The firmware transfer itself restores the upload value.
                continue;
            }
            assert!(
                ram::Handoff::prepare(bus, Receiver::Original, &before, Some(plan))?
                    .start(bus, &original)
                    .is_err()
            );
            assert_eq!(usb.state.lock().unwrap().starts, 0);
            continue;
        }
        ram::Handoff::prepare(bus, Receiver::Original, &before, Some(plan))?
            .start(bus, &original)?;
        match kind {
            Receive => ram::rx::listen(bus, &AtomicBool::new(false))?,
            Return => ram::prepare_rebind(bus, &original)?,
            PortWake | SystemWake | Continuous => (),
        }
        let state = usb.state.lock().unwrap();
        assert_eq!(state.uploads.len(), 2);
        assert_eq!(state.uploads[0].1, ram::rx::CODE);
        let data = &state.uploads[1].1;
        assert_eq!(
            data[228],
            match kind {
                Receive => 8,
                PortWake | SystemWake => 16,
                Return => 32,
                Continuous => 64,
            }
        );
        assert_eq!(data.len(), if kind == Receive { 612 } else { 736 });
        if kind == Return {
            assert!(data[512..612].iter().all(|&b| b == 0));
            continue;
        }
        assert_eq!(&data[512..516], &1u32.to_le_bytes());
        assert_eq!(&data[516..522], &PEER);
        assert!(data[522..612].iter().all(|&b| b == 0));
        assert!(traffic.writes.try_recv().is_err());
    }
    Ok(())
}

#[cfg(xax_wake_ram)]
#[test]
fn wake_ram_upload_preserves_the_quiet_linux_beacon() -> io::Result<()> {
    use super::loader::ram;
    let (usb, traffic, before) = quiet_adapter();
    let bus = Port(&usb);
    // Neither cold path can take over here. The handoff path also rejects
    // an active MAC, running MCU, changed beacon or a pairing window.
    assert!(ram::start(bus, ram::Mode::Listener).is_err());
    assert!(
        ram::start(
            bus,
            ram::Mode::Button {
                self_powered: false
            }
        )
        .is_err()
    );
    for (reg, value) in [(0x730, 0x801140fb), (0x1004, 12), (0xc050, 1)] {
        let original = usb
            .state
            .lock()
            .unwrap()
            .registers
            .insert((6, reg), value)
            .unwrap();
        assert!(ram::Handoff::prepare(bus, Receiver::Original, &before, None).is_err());
        usb.state
            .lock()
            .unwrap()
            .registers
            .insert((6, reg), original);
    }
    let mut open = before;
    open.slot[20 + 46] = 1;
    assert!(ram::Handoff::prepare(bus, Receiver::Original, &open, None).is_err());
    assert!(usb.state.lock().unwrap().uploads.is_empty());
    ram::Handoff::prepare(bus, Receiver::Original, &before, None)?
        .start(bus, &wake_identity(Receiver::Original)?)?;
    let state = usb.state.lock().unwrap();
    assert_eq!(
        (state.starts, state.usb_resets, state.firmware_resets),
        (1, 0, 0)
    );
    assert_eq!(state.uploads.len(), 2);
    assert_eq!(state.uploads[1].1[12..96], before.slot);
    assert!(
        state
            .mac_writes
            .iter()
            .all(|&(k, _)| matches!(k, 0x800 | 0x9a0 | 0x9a4 | 0x9a8 | 0x9c4 | 0xa6c))
    );
    assert!(traffic.writes.try_recv().is_err());
    Ok(())
}

#[cfg(xax_wake_ram)]
#[test]
fn wake_ram_upload_is_cold_and_bounded() -> io::Result<()> {
    use super::loader::ram;
    let (usb, host) = adapter();
    let bus = Port(&usb);
    for (chip, status, mac, timer) in [
        (0, 0, 3, 0),
        (0x76320044, 1, 3, 0),
        (0x76320044, 0, 0, 0),
        (0x76320044, 0, 12, 0),
        (0x76320044, 0, 3, 1 << 20),
    ] {
        let mut state = usb.state.lock().unwrap();
        state.registers.extend([
            ((6, 0), chip),
            ((0x46, 0x230), status),
            ((6, 0x1004), mac),
            ((6, 0x1114), timer),
            ((0x46, 0x2800), 0x08000003),
            ((0x46, 0x2100), 0x60820040),
        ]);
        drop(state);
        assert!(ram::start(bus, ram::Mode::Listener).is_err());
    }
    {
        let mut state = usb.state.lock().unwrap();
        assert!(state.uploads.is_empty() && state.mac_writes.is_empty());
        state.registers.insert((6, 0x1114), 0x640);
    }
    for (link, ep0) in [(0, 64), (3, 64), (0x0100_0001, 64), (0x0100_0003, 8)] {
        usb.state
            .lock()
            .unwrap()
            .registers
            .extend([((0x46, 0x2800), link), ((0x46, 0x2100), ep0)]);
        assert!(ram::start(bus, ram::Mode::Listener).is_err());
    }
    {
        let mut state = usb.state.lock().unwrap();
        assert!(state.uploads.is_empty() && state.mac_writes.is_empty());
        state.registers.insert((0x46, 0x2100), 64);
    }
    let mode = ram::Mode::Button {
        self_powered: false,
    };
    for (power, mask) in [(0, 0x3b7), (0x64f5, 0x3b7), (0x64f1, u32::MAX)] {
        usb.state
            .lock()
            .unwrap()
            .registers
            .extend([((0x46, 0x4404), power), ((0x46, 0x4418), mask)]);
        assert!(ram::start(bus, mode).is_err());
    }
    {
        let mut state = usb.state.lock().unwrap();
        assert!(state.uploads.is_empty() && state.mac_writes.is_empty());
        state.registers.insert((0x46, 0x4418), 0x3b7);
    }
    ram::start(bus, mode)?;
    {
        let state = usb.state.lock().unwrap();
        assert_eq!(
            (state.starts, state.usb_resets, state.firmware_resets),
            (1, 0, 0)
        );
        assert_eq!(state.uploads.len(), 2);
        let [(code, text), (data, values)] = &state.uploads[..] else {
            unreachable!()
        };
        assert_eq!((*code, *data), (0x80000, 0x110800));
        assert!(text.len() <= 4096 && values.len() <= 1024);
        assert_eq!(values[..4], 12u32.to_le_bytes());
        assert_eq!(values[228..232], 1u32.to_le_bytes());
        assert!(
            state
                .mac_writes
                .iter()
                .all(|&(k, _)| matches!(k, 0x800 | 0x9a0 | 0x9a4 | 0x9a8 | 0x9c4 | 0xa6c))
        );
        assert!(host.writes.try_recv().is_err());
    }
    Ok(())
}

#[test]
fn warm_probe_releases_only_a_verified_mt7632_lock_and_retries_only_if_stale() {
    for pid in ["02e6", "02fe"] {
        for (reg, value, expected) in [
            (0x7bc, 0, Some(true)),
            (0x7bc, 1, Some(false)), // a read takes the free semaphore
            (0x730, 0x801140fa, Some(true)),
            (0x730, 0, Some(true)),
            (0x730, 0x80000, None), // partial upload
            (0x730, u32::MAX, None),
            (0x7bc, 2, None),
            (0x7bc, u32::MAX, None),
            (0x708, 1, Some(true)),
            (0x708, 3, None),
            (0x708, 0x1000, None),
            (0x708, u32::MAX, None),
            (0, 0x76320045, None),
            (0x1004, 12, None),
            (0x1200, 1, None),
            (0x1200, 2, None),
        ] {
            let (usb, _) = adapter();
            usb.state.lock().unwrap().registers.extend([
                ((6, 0), 0x76320044),
                ((6, 0x730), 0x801140fb),
                ((6, 0x708), 0x1001),
                ((6, reg), value),
            ]);
            assert_eq!(
                handoff::warm_probe(Port(&usb), pid).ok(),
                expected,
                "{pid} {reg:#x}={value:#x}"
            );
            let state = usb.state.lock().unwrap();
            if expected.is_some() {
                assert_eq!(state.mac_writes, [(0x7bc, 1)]);
                assert_eq!(state.registers[&(6, 0x7bc)], 1);
            } else {
                assert!(state.mac_writes.is_empty());
            }
            assert_eq!(
                (state.usb_resets, state.firmware_resets, state.starts),
                (0, 0, 0)
            );
            assert!(state.uploads.is_empty());
        }
    }
    let (usb, _) = adapter();
    usb.state
        .lock()
        .unwrap()
        .registers
        .extend([((6, 0), 0x76120044), ((6, 0x708), 0x1001)]);
    assert!(!handoff::warm_probe(Port(&usb), "02fe").unwrap());
    assert!(handoff::warm_probe(Port(&usb), "02e6").is_err());
    assert!(usb.state.lock().unwrap().mac_writes.is_empty());
}

#[test]
fn wake_handoff_releases_patch_lock_only_in_stopped_loader() {
    for receiver in [Receiver::Original, Receiver::Slim7632, Receiver::Slim7612] {
        let locked = receiver != Receiver::Slim7612;
        for (reg, value, ok) in [
            (0x7bc, 1, true),
            (0x7bc, 0, true),
            (0x7bc, u32::MAX, !locked),
            (0, 0, false),
            (0, Receiver::Slim7612.revision(), !locked),
            (0, Receiver::Slim7632.revision(), locked),
            (0x708, 1, !locked),
            (0x708, 0x1000, false),
            (0x708, u32::MAX, false),
            (0x730, 1, false),
            (0x1004, 12, false),
            (0x1200, 1, false),
        ] {
            let (usb, _) = adapter();
            usb.state.lock().unwrap().registers.extend([
                ((6, 0), receiver.revision()),
                ((6, 0x708), 0x1001),
                ((6, 0x730), 0x801140fa),
                ((6, reg), value),
            ]);
            assert_eq!(
                handoff::release_patch_lock(Port(&usb), receiver).is_ok(),
                ok,
                "{receiver:?} {reg:#x}={value:#x}"
            );
            let state = usb.state.lock().unwrap();
            if ok && locked {
                assert_eq!(state.mac_writes, [(0x7bc, 1)]);
            } else {
                assert!(state.mac_writes.is_empty());
            }
        }
    }
}
