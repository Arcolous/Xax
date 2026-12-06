use crate::gip::Identity;
use std::{
    fs::{File, OpenOptions},
    io::{self, Error, ErrorKind, Read, Write},
    os::unix::fs::OpenOptionsExt,
};

const START: u32 = 2;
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

pub struct Hid(File);
impl Hid {
    pub fn create(
        name: &str,
        identity: Identity,
        address: &str,
        descriptor: &[u8],
    ) -> io::Result<Self> {
        Self::create_device(
            DeviceInfo {
                name,
                address,
                unique: "",
                bus: 3, // BUS_USB
                vendor: identity.vendor(),
                product: identity.product(),
                version: u16::from_le_bytes([descriptor[2], descriptor[3]]),
                country: descriptor[4],
            },
            &descriptor[9..],
        )
    }

    pub fn create_device(info: DeviceInfo, report: &[u8]) -> io::Result<Self> {
        let mut hid = Self(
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
        if self.0.write(event)? == event.len() {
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
        self.send(&event)
    }

    /// Respond to kernel reads of a numbered input report when one is provided.
    pub fn service(&mut self, input: Option<&[u8]>) -> io::Result<()> {
        let mut event = [0; DATA_MAX + 284];
        for _ in 0..16 {
            match self.0.read(&mut event) {
                Ok(0) => return Err(Error::new(ErrorKind::UnexpectedEof, "UHID closed")),
                Ok(n) if n >= 8 => {
                    let kind = u32::from_ne_bytes(event[..4].try_into().unwrap());
                    let reply = match kind {
                        START => {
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
