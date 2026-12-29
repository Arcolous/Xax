// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! The two control-request spaces and the four-byte aligned bulk OUT stream.
use super::{Transfers, io};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) struct Port<'a>(pub &'a dyn Transfers);

#[derive(Clone, Copy)]
pub(super) enum Register {
    Radio(u16),
    System(u16),
}

impl Register {
    fn request(self) -> (u8, u16) {
        match self {
            Self::Radio(offset) => (6, offset),
            Self::System(offset) => (0x46, offset),
        }
    }

    pub fn get(self, port: Port) -> io::Result<u32> {
        let (request, index) = self.request();
        let mut result = 0u32.to_le_bytes();
        port.0.control(0xc0, request | 1, 0, index, &mut result)?;
        Ok(u32::from_le_bytes(result))
    }

    pub fn put(self, port: Port, value: u32) -> io::Result<()> {
        let (request, index) = self.request();
        port.0
            .control(0x40, request, 0, index, &mut value.to_le_bytes())
    }

    pub fn update(self, port: Port, mask: u32, bits: u32) -> io::Result<()> {
        self.put(port, (self.get(port)? & !mask) | bits)
    }

    pub fn expect(self, port: Port, mask: u32, target: u32) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_millis(650);
        let mut sample = self.get(port)?;
        while sample & mask != target {
            if Instant::now() >= deadline {
                let (_, index) = self.request();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "register {index:#06x}: {sample:#010x} & {mask:#010x} did not reach {target:#010x}"
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
            sample = self.get(port)?;
        }
        Ok(())
    }
}

// The high half of the USB descriptor selects a destination. The low
// half counts the padded body, excluding the prefix and trailer.
#[derive(Clone, Copy)]
#[repr(u16)]
pub(super) enum Destination {
    Management = 0x0508,
    Upload = 0x1000,
    Station = 0x5000,
    Start = 0x5010,
    Mode = 0x5020,
    Adapter = 0x5030,
    Memory = 0x5080,
    Indicator = 0x5100,
    Power = 0x5140,
    Wake = 0x5180,
    Channel = 0x51e0,
    Calibrate = 0x51f0,
}

impl Port<'_> {
    pub fn send(self, destination: Destination, body: &[&[u8]]) -> io::Result<()> {
        let size = body
            .iter()
            .try_fold(0u16, |total, part| {
                total.checked_add(u16::try_from(part.len()).ok()?)
            })
            .and_then(|n| n.checked_next_multiple_of(4))
            .ok_or_else(|| io::Error::other("oversized USB frame"))?;
        let total = usize::from(size) + 8;
        let mut packet = zeroize::Zeroizing::new(Vec::with_capacity(total));
        packet.extend(size.to_le_bytes());
        packet.extend((destination as u16).to_le_bytes());
        for bytes in body {
            packet.extend_from_slice(bytes);
        }
        packet.resize(total, 0);
        let written = self.0.bulk(4, &mut packet, 1000).inspect_err(|error| {
            eprintln!(
                "USB bulk OUT 0x04 ({total} bytes, destination {:#06x}): {error}",
                destination as u16
            );
        })?;
        if written != total {
            return Err(io::Error::other("incomplete MT76 USB transfer"));
        }
        Ok(())
    }

    pub fn words<const N: usize>(
        self,
        destination: Destination,
        words: [u32; N],
    ) -> io::Result<()> {
        self.send(destination, &[words.map(u32::to_le_bytes).as_flattened()])
    }

    pub fn memory(self, offset: u32, bytes: &[u8]) -> io::Result<()> {
        self.send(
            Destination::Memory,
            &[&(0x410000 + offset).to_le_bytes(), bytes],
        )
    }

    pub fn power(self, enabled: bool) -> io::Result<()> {
        self.words(Destination::Power, [0x30 | u32::from(enabled)])
    }
}
