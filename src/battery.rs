// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! GIP Status Device reports and their Linux device-scoped power supplies.
use crate::{
    gip::Identity,
    hid::{DeviceInfo, Hid},
    wire::Mac,
};
use std::{
    fmt, io,
    time::{Duration, Instant},
};

// A System Control collection containing only battery data. The byte-wide
// Rechargeable usage also keeps hid-input attached to process EV_PWR reports
// without advertising any game controls.
#[rustfmt::skip]
const DESCRIPTOR: &[u8] = &[
    0x05, 0x01, 0x09, 0x80, 0xa1, 0x01, // Generic Desktop / System Control
    0x85, 0x01,                         // Report ID 1
    0x05, 0x06, 0x09, 0x20,             // Generic Device Controls / Battery Strength
    0x15, 0, 0x25, 100, 0x75, 8, 0x95, 1, 0x81, 2,
    0x05, 0x85, 0x09, 0x44,             // Battery System / Charging
    0x25, 1, 0x81, 2,
    0x09, 0x8b, 0x81, 2,                // Battery System / Rechargeable
    0xc0,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Reading {
    rechargeable: bool,
    charge: u8,
    level: u8,
}

impl Reading {
    fn percent(self) -> u8 {
        // GIP's top band includes near-full batteries. Use the midpoint of
        // XInput's 70–100% full band so UPower doesn't infer charge completion.
        [5, 25, 50, 85][usize::from(self.level)]
    }

    fn status(self) -> crate::status::Battery {
        crate::status::Battery {
            percent: self.percent(),
            estimated: true,
            rechargeable: self.rechargeable,
            charging: (self.charge < 2).then_some(self.charge == 1),
            charge_error: self.charge == 2,
        }
    }

    fn report(self) -> [u8; 4] {
        [
            1,
            self.percent(),
            u8::from(self.charge == 1),
            u8::from(self.rechargeable),
        ]
    }
}

impl fmt::Display for Reading {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let battery = self.status();
        let level =
            ["critically low", "low", "medium", "near full or full"][usize::from(self.level)];
        write!(f, "{}, {level}, {}", battery.kind(), battery.charge())
    }
}

fn open_supply(identity: Identity, name: &str, peer: Mac, slot: u8, index: u8) -> io::Result<Hid> {
    let [a, b, c, d, e, f] = peer;
    let unique = format!(
        "xax-{a:02x}{b:02x}{c:02x}{d:02x}{e:02x}{f:02x}-{:016x}-{index}",
        identity.device_id()
    );
    Hid::create_device(
        DeviceInfo {
            name,
            address: &format!("xax/{slot}/{index}/battery"),
            unique: &unique,
            // Physical VID/PID quirks describe a different report descriptor.
            bus: 0x06, // BUS_VIRTUAL
            vendor: 0,
            product: 0,
            version: 1,
            country: 0,
        },
        DESCRIPTOR,
    )
}

#[derive(Default)]
pub struct Battery {
    device: Option<Identity>,
    reading: Option<Reading>,
    hid: Option<Hid>,
    nickname: Option<String>,
    pending: bool,
    retry_at: Option<Instant>,
}

impl Battery {
    pub fn status(&self) -> Option<crate::status::Battery> {
        self.reading.map(Reading::status)
    }

    pub fn set_nickname(&mut self, nickname: Option<&str>) {
        // UHID fixes the name at creation. Reopen only this supply and
        // republish its current reading on the next service pass.
        if self.nickname.as_deref() != nickname {
            self.nickname = nickname.map(str::to_owned);
            self.hid = None;
            self.retry_at = None;
        }
    }

    pub fn identify(&mut self, identity: Identity) {
        // Metadata can refine the name after an early status created the supply.
        self.device = Some(identity);
        self.hid = None;
        self.retry_at = None;
    }

    pub fn update(&mut self, status: u8, slot: u8, index: u8, name: &str) {
        let kind = (status >> 2) & 3;
        if kind == 3 {
            return; // Reserved battery type conveys no presence information.
        }
        let reading = (kind != 0).then_some(Reading {
            rechargeable: kind == 2,
            charge: (status >> 4) & 3,
            level: status & 3,
        });
        if reading != self.reading {
            let label = crate::device_name::label(slot, index, name);
            match reading {
                Some(r) => println!("{label}: battery {r}"),
                None => println!("{label}: battery removed"),
            }
        }
        self.reading = reading;
        // Repeat on actual status packets, including across asynchronous HID probe.
        self.pending = reading.is_some();
        if reading.is_none() {
            self.hid = None;
            self.retry_at = None;
        }
    }

    pub fn service(&mut self, peer: Mac, slot: u8, index: u8, name: &str, now: Instant) {
        let (Some(reading), Some(identity)) = (self.reading, self.device) else {
            return;
        };
        if self.retry_at.is_some_and(|retry| now < retry) {
            return;
        }
        match self.publish(slot, name, reading.report(), |name| {
            open_supply(identity, name, peer, slot, index)
        }) {
            Ok(()) => self.retry_at = None,
            Err(e) => {
                if self.retry_at.is_none() {
                    eprintln!(
                        "{}: Linux battery unavailable (/dev/uhid): {e}",
                        crate::device_name::label(slot, index, name)
                    );
                }
                self.hid = None;
                self.retry_at = Some(now + Duration::from_secs(30));
            }
        }
    }

    fn publish(
        &mut self,
        slot: u8,
        model: &str,
        report: [u8; 4],
        create: impl FnOnce(&str) -> io::Result<Hid>,
    ) -> io::Result<()> {
        let hid = match &mut self.hid {
            Some(hid) => hid,
            None => {
                self.pending = true;
                let name =
                    crate::device_name::linux_name(slot, model, self.nickname.as_deref(), 127);
                self.hid.insert(create(&name)?)
            }
        };
        hid.service(Some(&report))?;
        if self.pending {
            hid.input(&report)?;
            self.pending = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_republishes_reading_once_and_clear_keeps_slot_and_model() -> io::Result<()> {
        let mut battery = Battery::default();
        let model = "Xbox One Wireless Controller";
        battery.update(0x9a, 1, 0, model);
        let report = battery.reading.unwrap().report();
        for (nickname, expected) in [
            (None, "[1] Xbox One Wireless Controller"),
            (Some("Main"), "[1] Main - Xbox One Wireless Controller"),
            (
                Some("José’s Pad"),
                "[1] José’s Pad - Xbox One Wireless Controller",
            ),
            (None, "[1] Xbox One Wireless Controller"),
        ] {
            let (device, reader) = Hid::test_pair()?;
            battery.set_nickname(nickname);
            battery.publish(1, model, report, |name| {
                assert_eq!(name, expected);
                Ok(device)
            })?;
            let mut event = [0; 16];
            let n = reader.recv(&mut event)?;
            assert_eq!(&event[6..n], &[1, 50, 1, 1]);
            battery.set_nickname(nickname);
            battery.publish(1, model, report, |_| {
                panic!("unchanged name reopened supply")
            })?;
            assert_eq!(
                reader.recv(&mut event).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
        battery.set_nickname(Some("New"));
        assert!(
            battery
                .publish(1, model, report, |_| Err(
                    io::ErrorKind::PermissionDenied.into()
                ))
                .is_err()
        );
        assert!(battery.hid.is_none());
        assert_eq!(battery.reading.unwrap().report(), report);
        battery.update(0x80, 1, 0, model);
        assert!(battery.status().is_none());
        Ok(())
    }

    #[test]
    fn standard_and_rechargeable_packs_report_four_bands_and_charge_changes() {
        let mut battery = Battery::default();
        for (level, pct) in [5, 25, 50, 85].into_iter().enumerate() {
            battery.update(0x84 | level as u8, 1, 0, "Test gamepad");
            assert_eq!(battery.reading.unwrap().report(), [1, pct, 0, 0]);
            battery.update(0x98 | level as u8, 1, 0, "Test gamepad");
            assert_eq!(battery.reading.unwrap().report(), [1, pct, 1, 1]);
        }
        battery.update(0xab, 1, 0, "Test gamepad");
        assert_eq!(
            battery.reading.unwrap().to_string(),
            "rechargeable, near full or full, charge error"
        );
        let error = battery.status().unwrap();
        assert!(error.charge_error && error.charging.is_none());
        battery.update(0x8f, 1, 0, "Test gamepad");
        assert_eq!(battery.reading.unwrap().report(), [1, 85, 0, 1]);
        battery.update(0x80, 1, 0, "Test gamepad");
        assert!(battery.reading.is_none());
        battery.update(0x8f, 1, 0, "Test gamepad");
        assert!(battery.reading.is_none());
    }
}
