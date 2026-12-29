// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Bind a USB port to its own Linux wireless interface. Never choose a
//! machine's first Wi-Fi radio, even while the USB driver is still probing.
use super::{Adapter, adapter_at};
use std::{
    fs, io,
    os::fd::AsFd,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

// A failed second probe can leave the very same lock held. Wait for a
// new enumeration instead of repeating a hardware write on every restart.
#[derive(Debug)]
pub struct Replug;

impl std::fmt::Display for Replug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("mt76x2u failed to bind after ROM patch recovery. Check the kernel log and reconnect the Xbox adapter")
    }
}

impl std::error::Error for Replug {}

pub fn needs_replug(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<Replug>())
}

impl Adapter {
    pub(crate) fn recover_driver(&self) -> io::Result<Self> {
        let current = self.wifi_device()?;
        if !crate::radio::handoff::recover_unbound(&current)? {
            return Ok(current);
        }
        let rebound = self.current_at(&self.sysfs())?;
        if rebound.driver.is_none() {
            return Err(io::Error::other(Replug));
        }
        Ok(rebound)
    }

    // Check the ASIC and closed beacon before claiming the interface.
    pub(crate) fn wake_beacon(&self) -> io::Result<(u32, crate::radio::handoff::Beacon)> {
        if !self.supports_wifi() || self.driver.as_deref() != Some("mt76x2u") {
            return Err(invalid());
        }
        let file = self.open_verified()?;
        let read = |offset| -> io::Result<u32> {
            let mut word = [0; 4];
            super::control(file.as_fd(), 0xc0, 7, 0, offset, &mut word)?;
            Ok(u32::from_le_bytes(word))
        };
        let revision = read(0)?;
        if !self.integrated() {
            crate::radio::handoff::Receiver::detect(&self.pid, revision)?;
        }
        Ok((revision, crate::radio::handoff::Beacon::read(read)?))
    }

    pub fn supports_wifi(&self) -> bool {
        matches!(self.pid.as_str(), "02e6" | "02fe")
            || (self.integrated() && self.driver.as_deref() == Some("mt76x2u"))
    }

    pub fn station(&self) -> io::Result<(String, u32)> {
        self.station_at(&self.sysfs())
    }

    /// Only a confirmed block on this receiver can explain a missing session.
    pub fn radio_block(&self) -> Option<io::Error> {
        self.station()
            .err()
            .filter(|e| e.kind() == io::ErrorKind::NetworkDown)
    }

    fn station_at(&self, device: &Path) -> io::Result<(String, u32)> {
        if !self.supports_wifi() {
            return Err(io::Error::other(
                "this receiver has no Linux mt76x2u support",
            ));
        }
        if self.driver.as_deref() != Some("mt76x2u") {
            return Err(io::Error::other(format!(
                "expected mt76x2u, found {}. Check the kernel driver and MediaTek firmware, then replug the adapter",
                self.driver.as_deref().unwrap_or("no driver")
            )));
        }
        let interface = device.join(format!("{}:1.0", self.port)).canonicalize()?;
        let mut station = None;
        let interfaces = fs::read_dir(interface.join("net")).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                io::Error::other("mt76x2u has not created a wireless interface yet. If switching from direct USB, unplug and reconnect the Xbox adapter")
            } else {
                e
            }
        })?;
        for entry in interfaces {
            let path = entry?.path();
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(invalid)?;
            let phy = path.join("phy80211");
            // Exclude the companion monitor and our own temporary AP, so
            // probe can also identify an adapter while a session is active.
            if fs::read_to_string(path.join("type"))?.trim() != "1" {
                continue;
            }
            let index = fs::read_to_string(phy.join("index"))?;
            if name == format!("xax{}ap", index.trim()) {
                continue;
            }
            if phy.join("device").canonicalize()? != interface {
                return Err(invalid());
            }
            let ifindex = fs::read_to_string(path.join("ifindex"))?
                .trim()
                .parse::<u32>()
                .map_err(|_| invalid())?;
            if ifindex == 0 || station.replace((name.to_owned(), ifindex)).is_some() {
                return Err(invalid());
            }
        }
        // The same port can already have a different device by the time
        // net/ appears. Plan also checks the ifindex after resolving the name.
        if !adapter_at(device)?
            .is_some_and(|a| a.node == self.node && a.pid == self.pid && a.driver == self.driver)
        {
            return Err(invalid());
        }
        let (name, index) = station.ok_or_else(invalid)?;
        check_block(&interface.join("net").join(&name).join("phy80211"), &name)?;
        Ok((name, index))
    }
}

// Never unblock the user's radios on their behalf. rfkill indexes change
// on each enumeration, so report only the one under this exact USB phy.
fn check_block(phy: &Path, name: &str) -> io::Result<()> {
    for entry in fs::read_dir(phy)? {
        let entry = entry?;
        let key = entry.file_name();
        let Some(id) = key
            .to_str()
            .and_then(|k| k.strip_prefix("rfkill")?.parse::<u32>().ok())
        else {
            continue;
        };
        if fs::read_to_string(entry.path().join("hard"))?.trim() == "1" {
            return Err(io::Error::new(
                io::ErrorKind::NetworkDown,
                format!("{name} is hardware blocked (rfkill {id})"),
            ));
        }
        if fs::read_to_string(entry.path().join("soft"))?.trim() == "1" {
            return Err(io::Error::new(
                io::ErrorKind::NetworkDown,
                format!(
                    "{name} is software blocked. To enable this receiver, run sudo rfkill unblock {id}"
                ),
            ));
        }
    }
    Ok(())
}

// The dedicated receiver has a pairing switch on GPIO 11. Endpoint zero
// is independent of the data interface owned by mt76x2u. Never claim it.
pub struct ReceiverControls {
    file: fs::File,
    edge: Press,
    retry_at: Option<Instant>,
    light: Indicator,
}

impl ReceiverControls {
    pub fn open(adapter: &Adapter) -> io::Result<Option<Self>> {
        if !adapter.supports_wifi() || adapter.driver.as_deref() != Some("mt76x2u") {
            return Err(invalid());
        }
        // Integrated boards have different control wiring. Software pairing
        // requires neither a physical switch nor USB control transfers.
        if adapter.integrated() {
            return Ok(None);
        }
        Ok(Some(Self {
            file: adapter.open_verified()?,
            edge: Press::default(),
            retry_at: None,
            light: Indicator::new(),
        }))
    }

    pub fn indicator(&self) -> Arc<AtomicU8> {
        self.light.requested.clone()
    }

    pub fn poll(&mut self) -> io::Result<bool> {
        self.light.sync(&self.file);
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return Ok(false);
        }
        let mut data = [0; 4];
        match super::control(self.file.as_fd(), 0xc0, 0x47, 0, 0x1c0, &mut data) {
            Ok(()) => {
                self.retry_at = None;
                Ok(self.edge.sample(u32::from_le_bytes(data)))
            }
            Err(e) if super::disconnected(&e) => Err(e),
            Err(e) => {
                // A temporary fault on the switch must not retire active
                // gamepads or turn a missed release into a new invitation.
                if self.retry_at.is_none() {
                    eprintln!("Cannot read pairing button: {e}. Use xax pair.");
                }
                self.edge = Press::default();
                self.retry_at = Some(Instant::now() + Duration::from_secs(1));
                Ok(false)
            }
        }
    }
}

impl Drop for ReceiverControls {
    fn drop(&mut self) {
        if self.light.applied != Some(OFF) {
            let _ = self
                .light
                .set(OFF, |reg, val| write_led(&self.file, reg, val));
        }
    }
}

// Both external models use MT_LED_S0(2) for the active-low light.
// The pattern only takes effect after the self-clearing MT_LED_CTRL_KICK(2).
// Both transfers run on the button thread, never in a controller wake window.
const OFF: u8 = 2;

fn write_led(file: &fs::File, reg: u16, value: u32) -> io::Result<()> {
    super::control(file.as_fd(), 0x40, 6, 0, reg, &mut value.to_le_bytes())
}

struct Indicator {
    requested: Arc<AtomicU8>,
    applied: Option<u8>,
    retry_at: Option<Instant>,
}

impl Indicator {
    fn new() -> Self {
        Self {
            requested: Arc::new(AtomicU8::new(OFF)),
            applied: None,
            retry_at: None,
        }
    }

    fn sync(&mut self, file: &fs::File) {
        if self.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let mode = self.requested.load(Ordering::Relaxed);
        if let Err(e) = self.set(mode, |reg, val| write_led(file, reg, val)) {
            if self.retry_at.is_none() && !super::disconnected(&e) {
                eprintln!("Cannot update Xbox adapter light: {e}");
            }
            self.retry_at = Some(Instant::now() + Duration::from_secs(1));
        } else {
            self.retry_at = None;
        }
    }

    fn set(
        &mut self,
        mode: u8,
        mut write: impl FnMut(u16, u32) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.applied == Some(mode) {
            return Ok(());
        }
        let pattern = match mode {
            0 => 0x3232_ffff, // 500 ms off, 500 ms on
            1 => 0,
            OFF => 0x00ff_ffff,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        self.applied = None;
        write(0x78c, pattern)?;
        write(0x770, 1 << 23)?;
        self.applied = Some(mode);
        Ok(())
    }
}

// Require a release before arming. A held switch at start, short glitch,
// or disconnected device must never open a pairing window.
#[derive(Default)]
struct Press {
    armed: bool,
    low: bool,
}

impl Press {
    fn sample(&mut self, gpio: u32) -> bool {
        if matches!(gpio, 0 | u32::MAX) {
            *self = Self::default();
            return false;
        }
        if gpio & (1 << 11) != 0 {
            self.armed = true;
            self.low = false;
            return false;
        }
        let pressed = self.armed && self.low;
        self.low = true;
        if pressed {
            self.armed = false;
        }
        pressed
    }
}

fn invalid() -> io::Error {
    io::Error::other("expected one stable wireless station on this Xbox adapter")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn only_matching_external_receivers_get_usb_button_and_light_controls() -> io::Result<()> {
        let node = std::env::temp_dir().join(format!("xax-controls-{}", std::process::id()));
        let mut adapter = Adapter {
            port: "1-1".into(),
            pid: String::new(),
            node,
            driver: Some("mt76x2u".into()),
        };
        for pid in ["02f9", "091e"] {
            adapter.pid = pid.into();
            assert!(ReceiverControls::open(&adapter)?.is_none());
        }
        let mut descriptor = [0; 18];
        descriptor[..2].copy_from_slice(&[18, 1]);
        descriptor[8..10].copy_from_slice(&0x045eu16.to_le_bytes());
        for pid in [0x02e6u16, 0x02fe] {
            descriptor[10..12].copy_from_slice(&pid.to_le_bytes());
            fs::write(&adapter.node, descriptor)?;
            adapter.pid = format!("{pid:04x}");
            let mut controls = ReceiverControls::open(&adapter)?.unwrap();
            controls.light.applied = Some(OFF);
            assert_eq!(controls.indicator().load(Ordering::Relaxed), OFF);
        }
        adapter.pid = "02e6".into();
        assert!(ReceiverControls::open(&adapter).is_err());
        fs::remove_file(adapter.node)
    }

    #[test]
    fn dongle_light_triggers_each_change_once_and_retries_incomplete_writes() -> io::Result<()> {
        let mut light = Indicator::new();
        let mut writes = Vec::new();
        for mode in [OFF, OFF, 1, 1, 0, 0, OFF] {
            light.set(mode, |reg, word| {
                writes.push((reg, word.to_le_bytes()));
                Ok(())
            })?;
        }
        let kick = (0x770, [0, 0, 0x80, 0]);
        let off = (0x78c, [0xff, 0xff, 0xff, 0]);
        assert_eq!(
            writes,
            [
                off,
                kick,
                (0x78c, [0; 4]),
                kick,
                (0x78c, [0xff, 0xff, 50, 50]),
                kick,
                off,
                kick
            ]
        );
        assert!(light.set(255, |_, _| unreachable!()).is_err());
        for failed in [0x78c, 0x770] {
            let result = light.set(1, |reg, _| {
                if reg == failed {
                    Err(io::ErrorKind::TimedOut.into())
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err());
            // If the command changed during a timeout, reassert the latest
            // state even when it matches the last successful transfer.
            writes.clear();
            light.set(OFF, |reg, word| {
                writes.push((reg, word.to_le_bytes()));
                Ok(())
            })?;
            assert_eq!(writes, [off, kick]);
        }
        Ok(())
    }

    #[test]
    fn pairing_requires_a_released_switch_and_two_low_samples_per_press() {
        let mut button = Press::default();
        let up = 0x00168c60;
        let down = 0x00168060;
        let events: Vec<_> = [
            down,
            down,
            up,
            down,
            up,
            down,
            down,
            down,
            down,
            up,
            down,
            down,
            up,
            0,
            0,
            u32::MAX,
            down,
            down,
        ]
        .into_iter()
        .enumerate()
        .filter_map(|(i, bits)| button.sample(bits).then_some(i))
        .collect();
        assert_eq!(events, [6, 11]);
    }

    #[test]
    fn resolves_only_the_requested_usb_station_and_rejects_port_reuse() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-station-{}", std::process::id()));
        let device = root.join("3-1.2");
        let interface = device.join("3-1.2:1.0");
        let phy = interface.join("ieee80211/phy3");
        fs::create_dir_all(&phy)?;
        for (key, value) in [
            ("idVendor", "045e"),
            ("idProduct", "02e6"),
            ("busnum", "3"),
            ("devnum", "9"),
        ] {
            fs::write(device.join(key), value)?;
        }
        let adapter = || adapter_at(&device).map(Option::unwrap);
        assert!(adapter()?.station_at(&device).is_err());
        symlink("/sys/bus/usb/drivers/mt76x2u", interface.join("driver"))?;
        symlink(&interface, phy.join("device"))?;
        fs::write(phy.join("index"), "3\n")?;
        let netdev = |name: &str, kind: &str, index: &str| -> io::Result<()> {
            let dir = interface.join("net").join(name);
            fs::create_dir_all(&dir)?;
            symlink(&phy, dir.join("phy80211"))?;
            fs::write(dir.join("type"), kind)?;
            fs::write(dir.join("ifindex"), index)
        };
        netdev("wlxabc", "1", "7\n")?;
        netdev("xax3ap", "1", "8")?;
        netdev("xax3rx", "803", "9")?;
        for pid in ["02e6", "02fe", "02f9", "091e"] {
            fs::write(device.join("idProduct"), pid)?;
            assert_eq!(adapter()?.station_at(&device)?, ("wlxabc".into(), 7));
        }
        let block = phy.join("rfkill17");
        fs::create_dir(&block)?;
        fs::write(block.join("soft"), "1\n")?;
        fs::write(block.join("hard"), "0\n")?;
        let blocked = adapter()?.station_at(&device).unwrap_err();
        assert_eq!(blocked.kind(), io::ErrorKind::NetworkDown);
        assert!(blocked.to_string().contains("rfkill unblock 17"));
        fs::write(block.join("hard"), "1\n")?;
        assert!(
            adapter()?
                .station_at(&device)
                .unwrap_err()
                .to_string()
                .contains("hardware blocked")
        );
        fs::write(block.join("hard"), "0")?;
        fs::write(block.join("soft"), "0")?;
        assert_eq!(adapter()?.station_at(&device)?, ("wlxabc".into(), 7));
        fs::remove_dir_all(block)?;
        let original = adapter()?;
        fs::write(device.join("devnum"), "10")?;
        assert!(original.station_at(&device).is_err());
        netdev("second", "1", "10")?;
        assert!(adapter()?.station_at(&device).is_err());
        fs::write(device.join("idVendor"), "0e8d")?;
        assert!(adapter_at(&device)?.is_none());
        fs::remove_dir_all(root)
    }
}
