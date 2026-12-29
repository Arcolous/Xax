// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

// Hash the actual control setup, register data, bulk framing and timeouts.
// These are Xax's own simulated USB transactions, using synthetic keys.
struct Trace<'a> {
    device: &'a Adapter,
    bytes: Mutex<Vec<u8>>,
}

impl Transfers for Trace<'_> {
    fn stats(&self) -> crate::usb::Stats {
        self.device.stats()
    }

    fn reset(&self) -> io::Result<()> {
        self.bytes.lock().unwrap().push(0);
        self.device.reset()
    }
    fn control(&self, kind: u8, req: u8, value: u16, reg: u16, data: &mut [u8]) -> io::Result<()> {
        self.device.control(kind, req, value, reg, data)?;
        let mut log = self.bytes.lock().unwrap();
        log.extend([1, kind, req]);
        log.extend(value.to_le_bytes());
        log.extend(reg.to_le_bytes());
        log.extend((data.len() as u16).to_le_bytes());
        log.extend_from_slice(data);
        Ok(())
    }
    fn bulk(&self, ep: u8, data: &mut [u8], timeout: u32) -> io::Result<usize> {
        let mut log = self.bytes.lock().unwrap();
        log.extend([2, ep]);
        log.extend(timeout.to_le_bytes());
        log.extend((data.len() as u32).to_le_bytes());
        log.extend_from_slice(data);
        self.device.bulk(ep, data, timeout)
    }
    fn receive(&self, ep: crate::usb::InputEndpoint, timeout: u16) -> io::Result<Vec<u8>> {
        self.device.receive(ep, timeout)
    }
}

fn exercise_adapter(pid: &str) -> io::Result<()> {
    let (device, _host) = adapter();
    let usb = Trace {
        device: &device,
        bytes: Mutex::default(),
    };
    let image = firmware();
    for cold in [true, false] {
        if !cold {
            let mut state = device.state.lock().unwrap();
            state.factory.extend([
                (4, 0x11332262),
                (8, 0x9988),
                (0x9c, 0x26820000),
                (0x58, 0xc5818110),
                (0x68, 0x82812000),
                (0x7c, 0xc2c12d00),
            ]);
        }
        let mut radio = Radio::init(&usb, pid, None, &image, &AtomicBool::new(false))?;
        for mode in 0..=2 {
            radio.led(mode)?;
        }
        for _ in 0..12 {
            radio.next_channel(true)?;
        }
        for id in 1..=16 {
            let peer = [2, 3, 4, 5, 6, id];
            radio.pair(peer)?;
            radio.associate(id, peer)?;
            radio.gip(id, peer, false, &[4, 32, 1, 0])?;
            radio.install_key(id, &[id; 16], 1)?;
            radio.enable_encryption(id, peer)?;
            radio.gip(id, peer, true, &[9, 0, id, 1, 0])?;
            radio.gip(id, peer, true, &[0x60, 0, id, 0])?;
            radio.disassociate(peer)?;
            radio.remove(id)?;
        }
        radio.suspend(cold)?;
        let bytes = std::mem::take(&mut *usb.bytes.lock().unwrap());
        let expected = match (cold, pid) {
            (true, "02fe") => "117ebc76d4d4295e8be5c540023b0683564d8ebe96cf358757460e12740cd762",
            (true, _) => "30fc858ed666da359640cf7418f5416b086b496b0a5b4e348b5484f9d43e258b",
            (false, _) => "f46dcbcabc09dc8ac31245c138a2ac520f6959cdf10e0fdd4d9668851ab2d39c",
        };
        assert_eq!(
            crate::trust::fingerprint(&bytes),
            expected,
            "{pid} cold={cold}"
        );
    }
    Ok(())
}

#[test]
fn original_usb_contract() -> io::Result<()> {
    exercise_adapter("02e6")
}
#[test]
fn slim_usb_contract() -> io::Result<()> {
    exercise_adapter("02fe")
}
#[test]
fn first_integrated_usb_contract() -> io::Result<()> {
    exercise_adapter("02f9")
}
#[test]
fn second_integrated_usb_contract() -> io::Result<()> {
    exercise_adapter("091e")
}
