// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Boot a resident image or transfer the sections of a verified firmware file.
use super::{
    UsbBoot, io,
    transport::{
        Destination, Port,
        Register::{Radio, System},
    },
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread::sleep,
    time::Duration,
};

pub(super) const CODE: u32 = 0x80000;
const DATA: u32 = 0x110800;
const ADDRESS: super::transport::Register = System(0x230);
const COUNT: super::transport::Register = System(0x234);
const SETTLE: Duration = Duration::from_millis(500);

pub(super) mod ram;
mod sample;

pub fn firmware_parts(image: &[u8]) -> io::Result<(&[u8], &[u8])> {
    let Some((header, payload)) = image.split_first_chunk::<32>() else {
        return Err(io::Error::other("short firmware header"));
    };
    let fields = header.as_chunks::<4>().0;
    let instructions = u32::from_le_bytes(fields[0]) as usize;
    let data = u32::from_le_bytes(fields[1]) as usize;
    if instructions == 0 || data == 0 || payload.len().checked_sub(data) != Some(instructions) {
        return Err(io::Error::other("invalid firmware section lengths"));
    }
    Ok(payload.split_at(instructions))
}

pub(super) struct Image<'a> {
    pub code: &'a [u8],
    pub data: &'a [u8],
    pub slim: bool,
}

impl Image<'_> {
    fn needs_transfer(&self, status: u32) -> bool {
        // A failed transfer leaves a destination address in place of
        // the ready flag. Discard the partial image, even on the last block.
        status == 0
            || [(CODE, self.code), (DATA, self.data)]
                .into_iter()
                .any(|(start, bytes)| {
                    status
                        .checked_sub(start)
                        .is_some_and(|offset| (offset as usize) < bytes.len())
                })
    }

    pub fn upload(&self, bus: Port) -> io::Result<()> {
        let vectors = if self.slim { 64 } else { 0 };
        let (last, first) = self.code.split_at_checked(vectors).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "short slim firmware vector block",
            )
        })?;
        System(0x9018).put(bus, 0xc00000)?;
        Radio(0x800).put(bus, 1)?;
        Radio(0x9a0).put(bus, 0x400230)?;
        Radio(0x9a4).put(bus, 1)?;
        Radio(0x9a8).put(bus, 1)?;
        Radio(0x9c4).put(bus, 0x44)?;
        Radio(0xa6c).put(bus, 3)?;

        // The last section is empty on the original and integrated adapters.
        for (start, section) in [
            (CODE + vectors as u32, first),
            (DATA, self.data),
            (CODE, last),
        ] {
            if section.len() > (u32::MAX - start) as usize {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "firmware address overflow",
                ));
            }
            const CHUNK: usize = 14 * 1024;
            for (i, payload) in section.chunks(CHUNK).enumerate() {
                let address = start + (i * CHUNK) as u32;
                let count = (payload.len().next_multiple_of(4) as u32) << 16;
                ADDRESS.put(bus, address)?;
                COUNT.put(bus, count)?;
                bus.send(Destination::Upload, &[payload])?;
                COUNT.expect(bus, !0, count | 0xc0000000)?;
            }
        }
        ADDRESS.put(bus, 0)
    }

    pub fn boot<T>(
        &self,
        bus: Port,
        previous_driver: Option<&str>,
        stop: &AtomicBool,
        configure: impl Fn(UsbBoot) -> io::Result<T>,
    ) -> io::Result<T> {
        let takeover = previous_driver == Some("mt76x2u");
        let cold = || -> io::Result<T> {
            // A Wi-Fi image can have a valid ready flag. Always start a
            // takeover from the vendor reset, even after USB recovery.
            if takeover {
                println!("Replacing mt76x2u Wi-Fi firmware with Xbox firmware");
                vendor_reset(bus)?;
                cancelled(stop)?;
            }
            println!("MT76 firmware cold upload");
            self.upload(bus)?;
            restart(bus)?;
            sleep(SETTLE);
            ADDRESS.expect(bus, 1, 1)?;
            configure(if takeover {
                UsbBoot::Mt76x2uTakeover
            } else {
                UsbBoot::ColdUpload
            })
        };
        let warm = || -> io::Result<T> {
            restart(bus)?;
            ADDRESS.expect(bus, 1 << 31, 1 << 31)?;
            sleep(SETTLE);
            configure(match previous_driver {
                Some("xone-dongle" | "xone_dongle") => UsbBoot::XoneResident,
                _ => UsbBoot::Resident,
            })
        };
        let mut recovery = Some(bus.0);
        loop {
            cancelled(stop)?;
            let result = if takeover {
                cold()
            } else if self.needs_transfer(ADDRESS.get(bus)?) {
                // Ordinary cold startup errors go straight to the supervisor.
                return cold();
            } else {
                println!("MT76 firmware warm reset");
                retry_warm_start(stop, warm)
            };
            let Err(error) = result else {
                return result;
            };
            let Some(device) = recovery.take().filter(|_| {
                error.kind() == io::ErrorKind::TimedOut && !stop.load(Ordering::Relaxed)
            }) else {
                return Err(error);
            };
            eprintln!("Radio initialization timed out ({error}). Resetting USB device.");
            device
                .reset()
                .inspect_err(|e| eprintln!("USB reset recovery failed: {e}"))?;
        }
    }
}

// The MCU reset used before a firmware transfer, distinct from a USB bus
// reset and from starting the image already in instruction memory.
pub(super) fn vendor_reset(bus: Port<'_>) -> io::Result<()> {
    bus.0.control(0x40, 1, 1, 0, &mut [])?;
    sleep(Duration::from_millis(5));
    Ok(())
}

fn restart(bus: Port) -> io::Result<()> {
    System(0x130).update(bus, 1 << 19, 0)?;
    bus.0.control(0x40, 1, 0x12, 0, &mut [])
}

fn cancelled(stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Relaxed) {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

pub(super) fn retry_warm_start<T>(
    stop: &AtomicBool,
    mut start: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    cancelled(stop)?;
    let mut result = start();
    for attempt in 1..=2 {
        let Err(error) = &result else { break };
        if error.kind() != io::ErrorKind::TimedOut || stop.load(Ordering::Relaxed) {
            break;
        }
        eprintln!(
            "Warm initialization attempt {attempt}/3 timed out: {error}. Retrying from firmware reset."
        );
        sleep(SETTLE);
        cancelled(stop)?;
        result = start();
    }
    result
}
