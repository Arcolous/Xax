// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Adapter lifecycle and controller traffic over the Xax USB interface.
use crate::{
    registers::MAC_DEFAULTS,
    usb::Transfers,
    wire::{self, Mac},
};
use calibration::Tuning;
pub use loader::firmware_parts;
use std::{io, sync::atomic::AtomicBool, time::Duration};
use transport::{Destination, Port, Register::Radio as Reg};

// Only the hardware tests need register dumps and interactive prompts.
macro_rules! wake_trace {
    ($($arg:tt)*) => {
        if cfg!(xax_wake_lab) {
            println!($($arg)*);
        }
    };
}

mod calibration;
pub(crate) mod handoff;
mod loader;
mod transport;

fn prepare_link(bus: Port) -> io::Result<Mac> {
    bus.words(Destination::Start, [1, 1])?;
    bus.power(true)?;
    bus.words(Destination::Mode, [2])?;
    for (offset, value) in MAC_DEFAULTS {
        Reg(offset).put(bus, value)?;
    }
    calibration::trim(bus)?;
    for offset in [0x2320, 0x2324] {
        Reg(offset).put(bus, 0x18365efa)?;
    }

    let mac = calibration::address(bus)?;
    for offset in [0x1008, 0x1010] {
        bus.memory(offset, &mac)?;
    }
    bus.send(Destination::Adapter, &[&[0; 4], &mac])?;
    bus.words(Destination::Adapter, [5, 64])?;

    for offset in [0x1004, 0x504, 0x50c] {
        Reg(offset).put(bus, 0)?;
    }
    for params in [[2, 0], [3, 1], [4, 0]] {
        bus.words(Destination::Calibrate, params)?;
    }
    Reg(0x1004).put(bus, 12)?;
    Ok(mac)
}

// Record which path actually completed, including after a retry. Never
// expose the driver's name, a firmware path or USB identifiers from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsbBoot {
    ColdUpload,
    Mt76x2uTakeover,
    XoneResident,
    Resident,
}

pub struct Radio<'a> {
    bus: Port<'a>,
    pub mac: Mac,
    tuning: Tuning,
    boot: UsbBoot,
}

enum Operation {
    Active,
    Listening,
    Off,
}

impl<'a> Radio<'a> {
    pub fn init(
        usb: &'a dyn Transfers,
        pid: &str,
        previous_driver: Option<&str>,
        image: &[u8],
        stop: &AtomicBool,
    ) -> io::Result<Self> {
        let (code, data) = firmware_parts(image)?;
        let firmware = loader::Image {
            code,
            data,
            slim: pid == "02fe",
        };
        let bus = Port(usb);
        firmware.boot(bus, previous_driver, stop, |boot| {
            let mac = prepare_link(bus)?;
            let tuning = Tuning::scan(bus)?;
            let radio = Self {
                bus,
                mac,
                tuning,
                boot,
            };
            std::thread::sleep(Duration::from_secs(1));
            radio.transition(Operation::Active)?;
            Ok(radio)
        })
    }

    fn transition(&self, mode: Operation) -> io::Result<()> {
        let channel = u32::from(self.tuning.current()) << 8;
        // Arm the wake channel before enabling wake routing.
        // On resume restore firmware routing before clearing the channel flag.
        match mode {
            Operation::Active => {
                self.bus.words(Destination::Wake, [3, 0])?;
                self.bus.words(Destination::Wake, [1, channel])
            }
            Operation::Listening => {
                self.led(2)?;
                Reg(0x1004).put(self.bus, 0)?;
                self.bus.words(Destination::Wake, [1, channel | 1])?;
                self.bus.words(Destination::Wake, [3, 1])
            }
            Operation::Off => {
                self.led(2)?;
                self.bus.power(false)
            }
        }
    }

    // Select before starting the beacon. A stale hint must never introduce
    // a channel outside this receiver's calibrated list.
    pub(crate) fn start_channel(&mut self, channel: u8) -> io::Result<bool> {
        if self.channel() != channel {
            if !self.alternatives().any(|ch| ch == channel) {
                return Ok(false);
            }
            self.tuning.select(self.bus, channel)?;
        }
        self.confirm_channel();
        Ok(true)
    }

    pub(crate) fn confirm_channel(&mut self) {
        self.tuning.prefer_current();
    }

    pub fn suspend(&self, wake: bool) -> io::Result<()> {
        self.pairing(false)?;
        self.transition(if wake {
            Operation::Listening
        } else {
            Operation::Off
        })
    }

    pub fn shutdown(&self) -> io::Result<()> {
        self.transition(Operation::Off)
    }
}

// Firmware numbers queues from zero. The same controller occupies the
// following row in each hardware table because row zero is reserved.
struct Station(u8);
impl Station {
    fn new(id: u8) -> io::Result<Self> {
        id.checked_sub(1)
            .map(Self)
            .ok_or_else(|| io::Error::other("reserved broadcast ID"))
    }

    fn write(&self, bus: Port, base: u32, stride: u32, data: &[u8]) -> io::Result<()> {
        bus.memory(base + stride * (1 + u32::from(self.0)), data)
    }

    fn transmit(&self, bus: Port, mut header: Vec<u8>, payload: &[u8]) -> io::Result<()> {
        let queue = if payload.first() == Some(&0x60) { 2 } else { 0 };
        let route = [0, 0, queue, self.0, 0, 0, 0, 0];
        let descriptor = wire::txwi(self.0, header.len() + payload.len(), false);
        header.resize(header.len().next_multiple_of(4), 0);
        bus.send(
            Destination::Station,
            &[&route, &descriptor, &header, payload],
        )
    }
}

impl Radio<'_> {
    fn management(&self, peer: Mac, kind: u16, body: &[u8]) -> io::Result<()> {
        let frame = wire::frame(kind, self.mac, peer, body);
        let descriptor = wire::txwi(255, frame.len(), false);
        self.bus
            .send(Destination::Management, &[&descriptor, &frame])
    }
}

pub struct DiscoveryStatus {
    pub before_hello: &'static str,
    pub stalled: bool,
}

// Only the controller session is shared. Hardware setup and packet I/O stay
// with their respective transports. Static dispatch keeps USB input monomorphic.
pub trait Wireless {
    fn bssid(&self) -> Mac;
    fn channel(&self) -> u8;
    fn timing_profile(&self) -> Option<crate::status::TimingProfile> {
        None
    }
    fn live_controllers(&self) -> std::collections::BTreeMap<u8, crate::status::TimingProfile> {
        Default::default()
    }
    // Only the transport knows the permitted channels and their scan order.
    fn alternatives(&self) -> impl Iterator<Item = u8>;
    fn tune(&mut self, channel: u8, pairing: bool) -> io::Result<()>;
    fn usb_stats(&self) -> Option<crate::usb::Stats>;
    fn usb_boot(&self) -> Option<UsbBoot> {
        None
    }
    fn led(&self, mode: u8) -> io::Result<()>;
    fn next_channel(&mut self, pairing: bool) -> io::Result<()> {
        let next = self.alternatives().next();
        if let Some(channel) = next {
            self.tune(channel, pairing)?;
        }
        Ok(())
    }
    fn restore_preferred_channel(&mut self) -> io::Result<()>;
    fn pairing(&self, enabled: bool) -> io::Result<()>;
    // For handshake replies, false means submission was not confirmed.
    // Leave the current step intact for the controller's next request.
    fn pair(&mut self, peer: Mac) -> io::Result<bool>;
    fn reset_pairing(&mut self, _opening: bool, _candidate: Option<Mac>) -> io::Result<()> {
        Ok(())
    }
    fn associate(&mut self, id: u8, peer: Mac) -> io::Result<bool>;
    fn enable_encryption(&self, id: u8, peer: Mac) -> io::Result<bool>;
    fn disassociate(&self, peer: Mac) -> io::Result<()>;
    // The USB firmware can transmit the final command before slot removal.
    // A host-managed Wi-Fi link must wait for the pad's next wake instead.
    fn power_off_unpaired(&mut self, id: u8, peer: Mac, packet: &[u8]) -> io::Result<()> {
        self.gip(id, peer, true, packet)?;
        self.disassociate(peer)
    }
    // Native firmware has no per-association wake or submission evidence.
    fn discovery_status(&self, _id: u8) -> Option<DiscoveryStatus> {
        None
    }
    fn identify_timeout(&mut self, _id: u8) -> Option<&'static str> {
        None
    }
    // A transport may hold delivery hints even for disconnected controllers.
    fn forget(&mut self, _peer: Mac) {}
    fn remove(&mut self, id: u8) -> io::Result<()>;
    // Native USB radio firmware monitors link activity itself.
    fn received(&mut self, _id: u8, _at: std::time::Instant, _data: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn install_key(&mut self, id: u8, key: &[u8; 16], pn: u64) -> io::Result<()>;
    fn gip(&self, id: u8, peer: Mac, secure: bool, data: &[u8]) -> io::Result<()> {
        self.submit_gip(id, peer, secure, data, crate::gip::Delivery::Ordinary)
    }
    fn submit_gip(
        &self,
        id: u8,
        peer: Mac,
        secure: bool,
        data: &[u8],
        delivery: crate::gip::Delivery,
    ) -> io::Result<()>;
}

impl Wireless for Radio<'_> {
    fn bssid(&self) -> Mac {
        self.mac
    }
    fn channel(&self) -> u8 {
        self.tuning.current()
    }

    fn usb_stats(&self) -> Option<crate::usb::Stats> {
        Some(self.bus.0.stats())
    }

    fn usb_boot(&self) -> Option<UsbBoot> {
        Some(self.boot)
    }

    fn led(&self, mode: u8) -> io::Result<()> {
        self.bus.words(Destination::Indicator, [mode.into()])
    }

    fn alternatives(&self) -> impl Iterator<Item = u8> {
        self.tuning.alternatives()
    }

    fn tune(&mut self, channel: u8, pairing: bool) -> io::Result<()> {
        self.tuning.select(self.bus, channel)?;
        self.pairing(pairing)
    }

    fn restore_preferred_channel(&mut self) -> io::Result<()> {
        self.tuning.restore_preferred(self.bus)
    }

    fn pairing(&self, enabled: bool) -> io::Result<()> {
        calibration::filter(self.bus, enabled)?;
        let beacon = wire::beacon(self.mac, self.tuning.current(), enabled);
        self.bus.memory(0xc000, &beacon)?;
        Reg(0x1114).put(self.bus, 0x1f0640)
    }

    fn pair(&mut self, peer: Mac) -> io::Result<bool> {
        self.management(peer, 0x70, &wire::PAIR_RESPONSE)?;
        Ok(true)
    }

    fn associate(&mut self, id: u8, peer: Mac) -> io::Result<bool> {
        let station = Station::new(id)?;
        station.write(self.bus, 0x1800, 8, &peer)?;
        self.bus
            .words(Destination::Adapter, [1, station.0.into(), 8000])?;
        self.management(peer, 0x10, &wire::ASSOC_RESPONSE)?;
        Ok(true)
    }

    fn disassociate(&self, peer: Mac) -> io::Result<()> {
        self.management(peer, 0xa0, &[1, 0])
    }

    fn remove(&mut self, id: u8) -> io::Result<()> {
        let station = Station::new(id)?;
        self.bus
            .words(Destination::Adapter, [2, station.0.into()])?;
        station.write(self.bus, 0x1800, 8, &[0; 6])?;
        station.write(self.bus, 0xa000, 8, &[0; 8])?;
        station.write(self.bus, 0xa800, 4, &[0; 4])?;
        station.write(self.bus, 0x8000, 32, &[0; 16])
    }

    fn install_key(&mut self, id: u8, key: &[u8; 16], pn: u64) -> io::Result<()> {
        if !(1..(1u64 << 48)).contains(&pn) {
            return Err(io::Error::other("invalid initial CCMP packet number"));
        }
        // MT76 stores PN0/1 before the reserved and ExtIV bytes, then PN2..5.
        let [a, b, c, d, e, f, _, _] = pn.to_le_bytes();
        let station = Station::new(id)?;
        station.write(self.bus, 0x8000, 32, key)?;
        station.write(self.bus, 0xa000, 8, &[a, b, 0, 0x20, c, d, e, f])?;
        station.write(self.bus, 0xa800, 4, &9u32.to_le_bytes())
    }

    fn enable_encryption(&self, id: u8, peer: Mac) -> io::Result<bool> {
        let frame = wire::frame(0x70, self.mac, peer, &wire::ENCRYPT_CONFIRM);
        Station::new(id)?.transmit(self.bus, frame, &[])?;
        Ok(true)
    }

    fn submit_gip(
        &self,
        id: u8,
        peer: Mac,
        secure: bool,
        data: &[u8],
        delivery: crate::gip::Delivery,
    ) -> io::Result<()> {
        let control = if secure { 0x4288 } else { 0x0288 };
        let mut header = wire::frame(control, self.mac, peer, &[0, 0]);
        header[2] = 144;
        Station::new(id)?.transmit(self.bus, header, data)?;
        delivery.submitted(std::time::Instant::now());
        Ok(())
    }
}

#[cfg(test)]
use {loader::retry_warm_start, std::sync::atomic::Ordering};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warm_start_recovers_after_a_timeout() {
        let mut attempts = 0;
        let result = retry_warm_start::<()>(&AtomicBool::new(false), || {
            attempts += 1;
            if attempts == 1 {
                return Err(io::Error::from_raw_os_error(nix::libc::ETIMEDOUT));
            }
            Ok(())
        });
        result.unwrap();
        assert_eq!(attempts, 2);
    }

    #[test]
    fn persistent_warm_timeout_returns_after_three_attempts() {
        let mut attempts = 0;
        let error = retry_warm_start::<()>(&AtomicBool::new(false), || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(nix::libc::ETIMEDOUT))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::ETIMEDOUT));
        assert_eq!(attempts, 3);
    }

    #[test]
    fn warm_start_propagates_device_loss_immediately() {
        let mut attempts = 0;
        let error = retry_warm_start::<()>(&AtomicBool::new(false), || {
            attempts += 1;
            Err(io::Error::from_raw_os_error(nix::libc::ENODEV))
        })
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::ENODEV));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn warm_start_honors_stop_before_retry() {
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let result = retry_warm_start::<()>(&stop, || {
            attempts += 1;
            stop.store(true, Ordering::Relaxed);
            Err(io::ErrorKind::TimedOut.into())
        });
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[test]
    fn firmware_sections_require_exact_lengths() {
        let mut image = vec![0; 40];
        image[0] = 4;
        image[4] = 4;
        image[36] = 0xfe;
        assert_eq!(firmware_parts(&image).unwrap().1, &[0xfe, 0, 0, 0]);
        for len in 0..40 {
            assert!(firmware_parts(&image[..len]).is_err())
        }
        image[..4].fill(255);
        assert!(firmware_parts(&image).is_err());
    }
}

#[cfg(test)]
pub(crate) mod synthetic_slim;
