// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Tests for a cold, unbound receiver with its radio off.
use super::*;

#[derive(Clone, Copy)]
pub(in crate::radio) enum Mode {
    Listener,
    Button { self_powered: bool },
}

const CODE_BYTES: &[u8] = include_bytes!(env!("XAX_RAM_CODE"));
const CONSTANTS: &[u8] = include_bytes!(env!("XAX_RAM_CONSTANTS"));

const _: () = {
    assert!(!CODE_BYTES.is_empty() && CODE_BYTES.len() <= 4096);
    assert!(!CONSTANTS.is_empty() && 256 + CONSTANTS.len() <= 512);
    assert!(CODE_BYTES.len().is_multiple_of(4) && CONSTANTS.len().is_multiple_of(4));
};

impl Mode {
    fn flags(self) -> u32 {
        match self {
            Self::Listener => 0,
            Self::Button { self_powered } => 1 | (u32::from(self_powered) << 1),
        }
    }
}

pub(super) fn upload_sample(
    bus: Port<'_>,
    receiver: Receiver,
    sample: &Sample,
    flags: u32,
) -> io::Result<()> {
    let mut data = sample.data(flags);
    data.extend(CONSTANTS);
    upload(bus, receiver, CODE_BYTES, &data)
}

pub(in crate::radio) fn start(bus: Port<'_>, mode: Mode) -> io::Result<()> {
    let sample = Sample::new();
    let chip = Radio(0).get(bus)?;
    if chip != Receiver::Original.revision() {
        return Err(io::Error::other("unexpected ASIC revision"));
    }
    let status = ADDRESS.get(bus)?;
    let mac = Radio(0x1004).get(bus)?;
    let timer = Radio(0x1114).get(bus)?;
    println!("ASIC {chip:08x}, MCU {status:08x}, MAC {mac:08x}, beacon timer {timer:08x}");
    // Cold tests require both MAC reset bits and no beacon timer.
    if status != 0 || mac & 0xf != 3 || timer & (1 << 20) != 0 {
        return Err(io::Error::other(
            "expected a cold, inactive original adapter",
        ));
    }

    check_link(bus, Receiver::Original)?;
    check_image(bus, &sample, matches!(mode, Mode::Button { .. }))?;
    upload_sample(bus, Receiver::Original, &sample, mode.flags())?;
    restart(bus)
}

#[test]
fn cold_and_handoff_tests_use_distinct_modes() {
    let sample = Sample::new();
    let data = sample.data(0);
    assert_eq!(data.len(), 256);
    assert_eq!(&data[228..256], &[0; 28]);
    assert_eq!(
        sample.data(
            Mode::Button {
                self_powered: false
            }
            .flags()
        )[228],
        1
    );
    assert_eq!(
        sample.data(Mode::Button { self_powered: true }.flags())[228],
        3
    );
    assert_eq!(sample.data(4)[228], 4);
}

#[test]
#[ignore = "requires a cold original adapter and explicit RAM test, see tests/wake-listener.sh --ram-test"]
fn cold_receiver_upload() -> io::Result<()> {
    let get = |key| std::env::var(key).map_err(io::Error::other);
    let adapter = crate::find(&get("XAX_RAM_PORT")?)?;
    let device = adapter.sysfs();
    if adapter.pid != "02e6"
        || adapter.driver.is_some()
        || fs::read_to_string(device.join("devnum"))?.trim() != get("XAX_RAM_NODE")?
        || Path::new(power::SLEEP).try_exists()?
    {
        return Err(io::Error::other(
            "expected the same unbound original adapter while awake",
        ));
    }
    let usb = Usb::open(&adapter, false)?;
    let bus = Port(&usb);
    let mode = match get("XAX_RAM_MODE")?.as_str() {
        "ram-test" => Mode::Listener,
        "usb-test" => Mode::Button {
            self_powered: suspend::self_powered(&device)?,
        },
        _ => return Err(io::Error::other("unknown receiver test")),
    };
    start(bus, mode)?;
    println!("RAM upload complete. Checking the listener over USB. Watch for blinking.");
    sleep(Duration::from_millis(100));
    let first = Report::read(bus, 0x1962)?;
    println!("First USB reply {first:?}");
    sleep(Duration::from_millis(50));
    let second = Report::read(bus, 0x43a5)?;
    println!("Second USB reply {second:?}");
    if first.frame == second.frame {
        return Err(io::Error::other("USB frame counter did not advance"));
    }
    println!("Receiver self-test passed. USB control transfers and frame clock verified.");
    if let Mode::Button { self_powered } = mode {
        return suspend::test(&usb, &device, self_powered, second);
    }
    sleep(Duration::from_secs(3));
    Ok(())
}
