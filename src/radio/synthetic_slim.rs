//! Hardware-free USB tests for the slim adapter (045e:02fe).
use super::*;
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
            (0x40, 6 | 0x46, 0) => {
                let mut word = u32::from_le_bytes(data.try_into().unwrap());
                if req == 6 {
                    state.mac_writes.push((reg, word));
                }
                if (req, reg) == (6, 0x24) {
                    word &= !(1 << 30); // eFuse read completed
                }
                state.registers.insert((req, reg), word);
            }
            (0xc0, 7 | 0x47, 0) => {
                let mut word = *state.registers.get(&(req - 1, reg)).unwrap_or(&0);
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
        Radio::init(&usb, pid, Some("mt76x2u"), &image, &stop)?;
        Radio::init(&usb, pid, None, &image, &stop)?;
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
    Radio::init(&usb, "02fe", None, &image, &stop)?;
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
fn discovery_selects_slim_firmware() -> io::Result<()> {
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
    assert_eq!(
        adapter.firmware(),
        Path::new("/usr/lib/firmware/xax/02fe.bin")
    );
    let [member, digest, _] = crate::firmware::catalog_entry(&adapter.pid).unwrap();
    assert_eq!(member, "FW_ACC_00U.bin");
    assert_eq!(
        digest,
        "48084d9fa53b9bb04358f3bb127b7495dc8f7bb0b3ca1437bd24ef2b6eabdf66"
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
    let port = format!("synthetic-{}", std::process::id());

    thread::scope(|scope| {
        let name = &port;
        let reader = scope.spawn(move || -> io::Result<()> {
            host.led(2);
            let initial = status::read(name)?;
            assert!(!initial.pairing && initial.devices.is_empty());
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
