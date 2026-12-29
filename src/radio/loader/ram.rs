// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! The original and slim adapters share a single embedded wake image.
//! No runtime file selection, download or firmware fallback.
use super::{sample::Sample, *};
use crate::{
    power,
    radio::handoff::{self, Receiver},
    usb::Usb,
};
use std::fs;
#[cfg(xax_wake_ram)]
use std::path::Path;

pub(in crate::radio) mod descriptors;
pub(in crate::radio) mod rx;
pub(in crate::radio) mod suspend;

#[cfg(xax_wake_ram)]
mod cold;
#[cfg(xax_wake_ram)]
pub(in crate::radio) use cold::{Mode, start};

impl Sample {
    fn data(&self, flags: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(736);
        for word in [
            self.radio.mac_ctrl,
            self.radio.bypass,
            self.radio.beacon_time,
        ] {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend(self.radio.slot);
        bytes.extend(self.policy);
        bytes.extend(self.rx);
        bytes.extend(flags.to_le_bytes());
        bytes.resize(256, 0);
        bytes
    }
}

fn check_link(bus: Port<'_>, receiver: Receiver) -> io::Result<()> {
    let chip = Radio(0).get(bus)?;
    if chip != receiver.revision() {
        return Err(io::Error::other("unexpected ASIC revision"));
    }
    // Check SSUSB before letting the receiver touch endpoint zero. A
    // high-speed USB device must have a nonzero address and a 64-byte EP0.
    let link = System(0x2800).get(bus)?;
    let ep0 = System(0x2100).get(bus)?;
    wake_trace!("USB link {link:08x}, endpoint zero {ep0:08x}");
    if link & 7 != 3 || link & 0x7f00_0000 == 0 || ep0 & 0x3ff != 64 {
        return Err(io::Error::other("unexpected USB controller layout"));
    }
    Ok(())
}

fn check_image(bus: Port<'_>, _sample: &Sample, wake: bool) -> io::Result<()> {
    #[cfg(xax_wake_lab)]
    if _sample.check() != 0 {
        return Err(io::Error::other("host listener self-test failed"));
    }
    if wake {
        let power = System(0x4404).get(bus)?;
        let enables = System(0x4418).get(bus)?;
        wake_trace!("USB power {power:08x}, interrupts {enables:08x}");
        if power & 0x64 != 0x60 || enables == u32::MAX {
            return Err(io::Error::other("unexpected USB power controls"));
        }
    }
    Ok(())
}

fn upload(bus: Port<'_>, receiver: Receiver, code: &[u8], data: &[u8]) -> io::Result<()> {
    Image {
        code,
        data,
        slim: receiver.slim(),
    }
    .upload(bus)?;
    wake_trace!(
        "Transferred {} instruction bytes and {} data bytes to RAM.",
        code.len(),
        data.len()
    );
    Ok(())
}

// The stock loader is still intact throughout preparation. Once the
// first upload write is attempted, only a verified RAM image can return.
pub(in crate::radio) struct Handoff<'a> {
    receiver: Receiver,
    sample: Sample,
    tsf: u32,
    profile: Option<rx::Plan<'a>>,
}

pub(in crate::radio) fn check_loader(
    bus: Port<'_>,
    receiver: Receiver,
    before: &handoff::Beacon,
) -> io::Result<()> {
    if handoff::quiet_sample(bus, before, "Stock loader")? & 1 != 0 {
        return Err(io::Error::other("firmware still running"));
    }
    check_link(bus, receiver)
}

fn query(bus: Port<'_>, tag: u16) -> io::Result<[u8; 16]> {
    let mut bytes = [0; 16];
    bus.0.control(0xc0, 0x58, tag, 0x4158, &mut bytes)?;
    Ok(bytes)
}

#[derive(Debug, PartialEq)]
struct Clocks {
    frame: u32,
    tsf: u32,
}

impl Clocks {
    fn decode(bytes: [u8; 16], tag: u16) -> io::Result<Self> {
        if &bytes[..4] != b"XAX\x02" || bytes[5] != 0 || bytes[6..8] != tag.to_le_bytes() {
            return Err(io::Error::other("invalid or stale RAM handoff reply"));
        }
        match bytes[4] {
            0 => Ok(Self {
                frame: u32::from_le_bytes(bytes[8..12].try_into().unwrap()) & 0x7ff,
                tsf: u32::from_le_bytes(bytes[12..].try_into().unwrap()),
            }),
            1 => Err(io::Error::other("MAC not idle after upload")),
            2 => Err(io::Error::other("beacon controls changed after upload")),
            3 => Err(io::Error::other("beacon memory changed after upload")),
            _ => Err(io::Error::other("unknown handoff result")),
        }
    }

    fn verify(&self, start: u32, next: &Self) -> io::Result<()> {
        let boot = self.tsf.wrapping_sub(start);
        let frames = next.frame.wrapping_sub(self.frame) & 0x7ff;
        let elapsed = next.tsf.wrapping_sub(self.tsf);
        wake_trace!("Across upload {boot} us, then {elapsed} us in {frames} USB frames.");
        if !(90_000..=2_000_000).contains(&boot)
            || !(35..=150).contains(&frames)
            || elapsed.abs_diff(frames * 1000) > 2_000
        {
            return Err(io::Error::other("radio and USB clocks did not agree"));
        }
        Ok(())
    }
}

impl<'a> Handoff<'a> {
    pub(in crate::radio) fn prepare(
        bus: Port<'_>,
        receiver: Receiver,
        before: &handoff::Beacon,
        profile: Option<rx::Plan<'a>>,
    ) -> io::Result<Self> {
        let tsf = Radio(0x111c).get(bus)?;
        check_loader(bus, receiver, before)?;
        let sample = Sample::from_beacon(*before);
        let wake = profile.as_ref().is_some_and(|p| p.kind.wake_controls());
        check_image(bus, &sample, wake)?;
        Ok(Self {
            receiver,
            sample,
            tsf,
            profile,
        })
    }

    pub(in crate::radio) fn start(
        self,
        bus: Port<'_>,
        original: &descriptors::Descriptors,
    ) -> io::Result<()> {
        let Self {
            receiver,
            sample,
            tsf,
            profile,
        } = self;
        match &profile {
            Some(plan) => {
                let mut data = sample.data(plan.kind.flags());
                plan.append(&mut data);
                if plan.kind.wake_controls() {
                    original.append(&mut data);
                }
                upload(bus, receiver, rx::CODE, &data)?;
            }
            #[cfg(xax_wake_ram)]
            None => cold::upload_sample(bus, receiver, &sample, 4)?,
            #[cfg(not(xax_wake_ram))]
            None => return Err(io::Error::other("a wake profile is required")),
        }
        if handoff::quiet_sample(bus, &sample.radio, "After transfer")? & 1 != 0 {
            return Err(io::Error::other("unexpected MCU restart"));
        }
        if let Some(plan) = profile {
            plan.verify(bus)?;
        }
        restart(bus)?;
        // The bootloader's register requests are no longer available.
        let clocks = |tag| Clocks::decode(query(bus, tag)?, tag);
        sleep(Duration::from_millis(100));
        let first = clocks(0x190a)?;
        sleep(Duration::from_millis(50));
        let second = clocks(0x62b5)?;
        first.verify(tsf, &second)?;
        wake_trace!(
            "RAM program verified the closed beacon twice. MAC idle, both clocks advancing."
        );
        Ok(())
    }
}

// The return image only accepts these fixed requests after both clocks
// have been proved. It implements neither of the ROM's register requests.
pub(in crate::radio) fn prepare_rebind(
    bus: Port<'_>,
    original: &descriptors::Descriptors,
) -> io::Result<()> {
    let mut reply = [[0; 4]; 4];
    bus.0
        .control(0xc0, 0x5a, 0x524f, 0x4158, reply.as_flattened_mut())?;
    let [signature, strap, config, reset] = reply.map(u32::from_le_bytes);
    wake_trace!("RAM SYS 200={strap:08x} 204={config:08x} 20c={reset:08x}");
    if signature != 0x06584158 || [strap, config, reset] != [1, 0x6801, 0x100] {
        return Err(io::Error::other(
            "unexpected RAM boot controls, no reset requested",
        ));
    }
    wake_trace!("Preparing the original high-speed configuration for driver reset.");
    // The listener only serves GET_DESCRIPTOR after entering rebind mode.
    // A lost status stage can be resolved by reading the full identity.
    // Never repeat the transition or accept a partial match.
    if let Err(e) = bus.0.control(0x40, 0x5a, 0x5253, 0x4158, &mut []) {
        if !matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ) {
            return Err(e);
        }
        eprintln!("USB return acknowledgment lost ({e}). Checking the receiver identity.");
    }
    original.verify(bus)
}

#[derive(Debug, PartialEq)]
struct Report {
    pressed: bool,
    host_checks: u8,
    frame: u32,
    suspends: u8,
    resume_irqs: u8,
    pulses: u8,
    pulse_ms: u8,
}

impl Report {
    fn decode(bytes: [u8; 16], tag: u16) -> io::Result<Self> {
        if &bytes[..4] != b"XAX\x01"
            || bytes[4] > 1
            || bytes[5] > bytes[12]
            || bytes[6..8] != tag.to_le_bytes()
        {
            return Err(io::Error::other(
                "invalid or stale receiver self-test report",
            ));
        }
        Ok(Self {
            pressed: bytes[4] != 0,
            host_checks: bytes[5],
            frame: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            suspends: bytes[12],
            resume_irqs: bytes[13],
            pulses: bytes[14],
            pulse_ms: bytes[15],
        })
    }

    fn read(bus: Port<'_>, tag: u16) -> io::Result<Self> {
        Self::decode(query(bus, tag)?, tag)
    }
}

#[test]
fn usb_report_requires_the_expected_version_tag_and_button_flag() {
    let mut bytes = *b"XAX\x01\x01\x01\x12\x34\x23\x01\x00\x00\x01\x00\x00\x00";
    assert_eq!(
        Report::decode(bytes, 0x3412).unwrap(),
        Report {
            pressed: true,
            host_checks: 1,
            frame: 0x123,
            suspends: 1,
            resume_irqs: 0,
            pulses: 0,
            pulse_ms: 0,
        },
    );
    assert!(Report::decode(bytes, 0x1234).is_err());
    for pos in [0, 3, 4, 5] {
        bytes[pos] ^= 2;
        assert!(Report::decode(bytes, 0x3412).is_err());
        bytes[pos] ^= 2;
    }
}

#[test]
fn handoff_needs_two_fresh_replies_and_both_clocks_even_across_wrap() {
    let bytes = *b"XAX\x02\0\0\x12\x34\xfe\x07\0\0\xff\xff\xff\xff";
    let first = Clocks::decode(bytes, 0x3412).unwrap();
    assert!(Report::decode(bytes, 0x3412).is_err());
    assert!(Clocks::decode(bytes, 0x3413).is_err());
    for (pos, v) in [(3, 1), (4, 1), (4, 2), (4, 3), (4, 4), (5, 1)] {
        let mut invalid = bytes;
        invalid[pos] = v;
        assert!(Clocks::decode(invalid, 0x3412).is_err());
    }
    let start = u32::MAX - 120_000;
    let next = Clocks {
        frame: 48,
        tsf: 49_999,
    };
    first.verify(start, &next).unwrap();
    assert!(first.verify(0, &next).is_err());
    assert!(first.verify(start, &first).is_err());
    assert!(first.verify(start, &Clocks { frame: 55, ..next }).is_err());
    assert!(
        first
            .verify(
                start,
                &Clocks {
                    tsf: first.tsf,
                    ..next
                }
            )
            .is_err()
    );
}
