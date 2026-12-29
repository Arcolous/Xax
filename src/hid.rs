// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use crate::gip::Identity;
use std::{
    fs::{File, OpenOptions},
    io::{self, Error, ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
    time::Instant,
};

const START: u32 = 2;
const NUMBERED_INPUT_REPORTS: u64 = 1 << 2;
const GET_REPORT: u32 = 9;
const GET_REPORT_REPLY: u32 = 10;
const CREATE2: u32 = 11;
const INPUT2: u32 = 12;
const SET_REPORT: u32 = 13;
const SET_REPORT_REPLY: u32 = 14;
const INPUT_REPORT: u8 = 2;
const DATA_MAX: usize = 4096;

pub struct DeviceInfo<'a> {
    pub name: &'a str,
    pub address: &'a str,
    pub unique: &'a str,
    pub bus: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub country: u8,
}

// Only accept short HID items in balanced Chatpad application collections.
// The kernel still parses the descriptor. Do not let a radio peer select
// USB-specific device drivers or expose unrelated top-level applications.
fn chatpad_report(mut report: &[u8]) -> bool {
    let mut depth = 0;
    let mut page = 0;
    let mut usage = None;
    let mut input = false;
    let (mut size, mut count, mut id) = (0, 0, 0);
    // Each input, output and feature report has its own size per report ID.
    let mut bits = [[0u32; 256]; 3];
    while let Some((&prefix, rest)) = report.split_first() {
        let len = [0, 1, 2, 4][usize::from(prefix & 3)];
        let Some((item, next)) = rest.split_at_checked(len) else {
            return false;
        };
        report = next;
        let mut raw = [0; 4];
        raw[..len].copy_from_slice(item);
        let value = u32::from_le_bytes(raw);
        match prefix & 0xfc {
            0x04 if value <= 0xffff => page = value,
            0x08 if len <= 2 && usage.is_none() => usage = Some((page, value)),
            0xa0 => {
                if depth == 0 && (value != 1 || !matches!(usage, Some((1, 5..=7) | (12, 1)))) {
                    return false;
                }
                if depth >= 8 || (depth > 0 && value == 1) {
                    return false;
                }
                depth += 1;
            }
            0xc0 if depth > 0 && len == 0 => depth -= 1,
            kind @ (0x80 | 0x90 | 0xb0) if depth > 0 && size > 0 && count > 0 => {
                let index = match kind {
                    0x80 => 0,
                    0x90 => 1,
                    _ => 2,
                };
                input |= kind == 0x80;
                let total = &mut bits[index][id];
                *total += size * count;
                if *total > (DATA_MAX as u32 - u32::from(id != 0)) * 8 {
                    return false;
                }
            }
            0x74 if value <= 32 => size = value,
            0x94 if value <= DATA_MAX as u32 => count = value,
            0x84 if (1..=255).contains(&value) => id = value as usize,
            // Logical/physical bounds, unit, usage ranges and local usages.
            0x14 | 0x24 | 0x34 | 0x44 | 0x54 | 0x64 | 0x18 | 0x28 | 0x08 if depth > 0 => (),
            _ => return false,
        }
        if prefix & 0x0c == 0 {
            usage = None;
        }
    }
    input && depth == 0
}

pub struct Hid {
    file: File,
    numbered: bool,
    pub(crate) last_activity: Option<Instant>,
}

impl Hid {
    fn new(file: File) -> Self {
        Self {
            file,
            numbered: false,
            last_activity: None,
        }
    }

    pub fn supports_chatpad(descriptor: &[u8]) -> bool {
        descriptor.get(9..).is_some_and(chatpad_report)
    }

    #[cfg(test)]
    pub fn test_pair() -> io::Result<(Self, std::os::unix::net::UnixDatagram)> {
        use std::os::{fd::OwnedFd, unix::net::UnixDatagram};
        let (device, reader) = UnixDatagram::pair()?;
        device.set_nonblocking(true)?;
        reader.set_nonblocking(true)?;
        Ok((Self::new(File::from(OwnedFd::from(device))), reader))
    }

    pub fn create(
        name: &str,
        identity: Identity,
        address: &str,
        descriptor: &[u8],
    ) -> io::Result<Self> {
        if !Self::supports_chatpad(descriptor) {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "unsupported Chatpad report descriptor",
            ));
        }
        Self::create_device(
            DeviceInfo {
                name,
                address,
                unique: "",
                bus: 6, // BUS_VIRTUAL
                vendor: identity.vendor(),
                product: identity.product(),
                version: u16::from_le_bytes([descriptor[2], descriptor[3]]),
                country: descriptor[4],
            },
            &descriptor[9..],
        )
    }

    pub fn create_device(info: DeviceInfo, report: &[u8]) -> io::Result<Self> {
        let mut hid = Self::new(
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(nix::libc::O_NONBLOCK)
                .open("/dev/uhid")?,
        );
        let mut event = CREATE2.to_ne_bytes().to_vec();
        for (text, width) in [(info.name, 128), (info.address, 64), (info.unique, 64)] {
            let start = event.len();
            event.resize(start + width, 0);
            let len = text.floor_char_boundary(width - 1);
            event[start..start + len].copy_from_slice(&text.as_bytes()[..len]);
        }
        event.extend((report.len() as u16).to_ne_bytes());
        event.extend(info.bus.to_ne_bytes());
        for value in [
            info.vendor,
            info.product,
            info.version,
            u16::from(info.country),
        ] {
            event.extend(u32::from(value).to_ne_bytes());
        }
        event.extend(report);
        hid.send(&event)?;
        Ok(hid)
    }

    fn send(&mut self, event: &[u8]) -> io::Result<()> {
        if self.file.write(event)? == event.len() {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::WriteZero, "short UHID event write"))
        }
    }

    pub fn input(&mut self, report: &[u8]) -> io::Result<()> {
        if report.is_empty() || report.len() > DATA_MAX {
            return Ok(());
        }
        let mut event = INPUT2.to_ne_bytes().to_vec();
        event.extend((report.len() as u16).to_ne_bytes());
        event.extend(report);
        self.send(&event)?;
        // A report ID alone must not turn a key release into activity.
        if report[usize::from(self.numbered)..].iter().any(|&b| b != 0) {
            self.last_activity = Some(Instant::now());
        }
        Ok(())
    }

    /// Respond to kernel reads of a numbered input report when one is provided.
    pub fn service(&mut self, input: Option<&[u8]>) -> io::Result<()> {
        let mut event = [0; DATA_MAX + 284];
        for _ in 0..16 {
            match self.file.read(&mut event) {
                Ok(0) => return Err(Error::new(ErrorKind::UnexpectedEof, "UHID closed")),
                Ok(n) if n >= 8 => {
                    let kind = u32::from_ne_bytes(event[..4].try_into().unwrap());
                    let reply = match kind {
                        START => {
                            if let Some(&flags) = event[4..n].first_chunk() {
                                self.numbered =
                                    u64::from_ne_bytes(flags) & NUMBERED_INPUT_REPORTS != 0;
                            }
                            // CREATE2 probes asynchronously. Resend on UHID_START.
                            if let Some(data) = input {
                                self.input(data)?;
                            }
                            continue;
                        }
                        GET_REPORT => GET_REPORT_REPLY,
                        SET_REPORT => SET_REPORT_REPLY,
                        _ => continue,
                    };
                    let mut bytes = reply.to_ne_bytes().to_vec();
                    bytes.extend(&event[4..8]);
                    if kind == GET_REPORT
                        && n >= 10
                        && event[9] == INPUT_REPORT
                        && let Some(data) = input.filter(|data| data.first() == Some(&event[8]))
                    {
                        bytes.extend(0u16.to_ne_bytes());
                        bytes.extend((data.len() as u16).to_ne_bytes());
                        bytes.extend(data);
                    } else {
                        bytes.extend((nix::libc::EOPNOTSUPP as u16).to_ne_bytes());
                    }
                    self.send(&bytes)?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_idle_reports_do_not_count_as_key_presses() -> io::Result<()> {
        let (mut hid, kernel) = Hid::test_pair()?;
        let mut start = START.to_ne_bytes().to_vec();
        start.extend(NUMBERED_INPUT_REPORTS.to_ne_bytes());
        kernel.send(&start)?;
        hid.service(None)?;
        hid.input(&[1, 0, 0])?;
        assert!(hid.last_activity.is_none());
        hid.input(&[1, 0, 4])?;
        assert!(hid.last_activity.is_some());
        Ok(())
    }

    #[test]
    fn chatpad_limits_the_whole_report_including_its_id() {
        let mut desc = vec![5, 1, 9, 6, 0xa1, 1, 0x75, 8, 0x96, 0, 16, 0x81, 2, 0xc0];
        assert!(chatpad_report(&desc));
        desc.splice(6..6, [0x85, 1]);
        assert!(!chatpad_report(&desc));
        desc[11..13].copy_from_slice(&4095u16.to_le_bytes());
        assert!(chatpad_report(&desc));
        desc.splice(15..15, [0x95, 1, 0x81, 2]);
        assert!(!chatpad_report(&desc));
        desc.splice(15..15, [0x85, 2]);
        assert!(chatpad_report(&desc));
    }

    #[test]
    fn only_bounded_chatpad_applications_reach_uhid() {
        let mut report = [
            5, 1, 9, 6, 0xa1, 1, 5, 7, 9, 4, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 1, 0x81, 2, 0xc0,
        ];
        assert!(chatpad_report(&report));
        for i in 0..report.len() {
            assert!(!chatpad_report(&report[..i]));
        }
        report[3] = 5;
        assert!(chatpad_report(&report));
        let mut composite = report.to_vec();
        report[3] = 2;
        composite.extend(report);
        assert!(!chatpad_report(&composite));
        assert!(!chatpad_report(&report));
        report[3] = 6;
        report[15] = 255;
        assert!(!chatpad_report(&report));
        assert!(!chatpad_report(&[0xfe, 0, 0]));
    }
}
