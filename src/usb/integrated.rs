// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Integrated Xbox receivers use model IDs absent from mt76x2u's USB table.
//! Ask Linux to probe a matching, unclaimed MT76x2 interface. Never detach
//! another driver or keep a dynamic USB match after probing.
use super::{Adapter, adapter_at};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::fd::AsFd,
    path::Path,
};

impl Adapter {
    pub fn integrated(&self) -> bool {
        matches!(self.pid.as_str(), "02f9" | "091e")
    }

    pub fn wifi_device(&self) -> io::Result<Self> {
        let device = self.sysfs();
        let current = self.current_at(&device)?;
        if !current.integrated() || current.driver.is_some() {
            return Ok(current);
        }
        let driver = Path::new("/sys/bus/usb/drivers/mt76x2u");
        // new_id matches by model, not port. Serialize probes and reject
        // ambiguous matches before touching the driver's dynamic ID table.
        let lock = File::open(driver).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("integrated receiver needs the Linux mt76x2u module: {e}"),
            )
        })?;
        lock.lock()?;
        let current = self.current_at(&device)?;
        if current.driver.is_some() {
            return Ok(current);
        }
        if super::adapters()?
            .iter()
            .any(|a| a.pid == self.pid && a.port != self.port)
        {
            return Err(io::Error::other(
                "cannot isolate two integrated receivers of the same model",
            ));
        }
        current.check_layout(&device)?;
        let mut version = [0; 4];
        super::control(
            current.open_verified()?.as_fd(),
            0xc0,
            7,
            0,
            0,
            &mut version,
        )?;
        let revision = u32::from_le_bytes(version);
        self.probe_integrated(driver, &device, revision)?;
        let bound = self.current_at(&device)?;
        if bound.driver.as_deref() != Some("mt76x2u") {
            return Err(io::Error::other(
                "mt76x2u did not bind the integrated receiver. Check the kernel log and MediaTek firmware",
            ));
        }
        Ok(bound)
    }

    pub(super) fn current_at(&self, device: &Path) -> io::Result<Self> {
        adapter_at(device)?
            .filter(|a| a.pid == self.pid && a.node == self.node && a.port == self.port)
            .ok_or_else(|| io::Error::other("adapter changed during startup or suspend"))
    }

    fn check_layout(&self, device: &Path) -> io::Result<()> {
        let intf = device.join(format!("{}:1.0", self.port));
        let invalid = || io::Error::other("unexpected integrated Xbox receiver USB layout");
        if fs::read_to_string(device.join("bNumInterfaces"))?.trim() != "1"
            || fs::read_to_string(intf.join("bInterfaceClass"))?.trim() != "ff"
            || fs::read_to_string(intf.join("bNumEndpoints"))?.trim() != "08"
        {
            return Err(invalid());
        }
        for ep in ["04", "05", "06", "07", "08", "09", "84", "85"] {
            if fs::read_to_string(intf.join(format!("ep_{ep}/bmAttributes")))?.trim() != "02" {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn probe_integrated(&self, driver: &Path, device: &Path, revision: u32) -> io::Result<()> {
        // MT_ASIC_VERSION, as checked by Linux is_mt76x2().
        if !self.integrated() || !matches!(revision >> 16, 0x7612 | 0x7632 | 0x7662 | 0x7602) {
            return Err(io::Error::other(format!(
                "unexpected integrated receiver ASIC {revision:08x}"
            )));
        }
        let id = format!("045e {}", self.pid);
        let new = driver.join("new_id");
        if fs::read_to_string(&new)?
            .lines()
            .any(|s| s.starts_with(&id))
        {
            return Err(io::Error::other(
                "mt76x2u already has a dynamic match for this receiver",
            ));
        }
        let mut remove = File::options().write(true).open(driver.join("remove_id"))?;
        let mut add = File::options().write(true).open(new)?;
        if self.current_at(device)?.driver.is_some() {
            return Err(io::Error::other("integrated receiver is already claimed"));
        }
        // The kernel inserts the ID before driver_attach(), which itself
        // can fail. Remove our temporary entry on either outcome.
        let probe = add.write_all(format!("{id} ff\n").as_bytes());
        remove.write_all(id.as_bytes())?;
        probe
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn integrated_probe_is_scoped_and_does_not_replace_existing_matches() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-integrated-{}", std::process::id()));
        let device = root.join("2-4");
        let intf = device.join("2-4:1.0");
        let driver = root.join("mt76x2u");
        let add = driver.join("new_id");
        let remove = driver.join("remove_id");
        fs::create_dir_all(&intf)?;
        fs::create_dir_all(&driver)?;
        for (key, value) in [
            ("idVendor", "045e"),
            ("busnum", "2"),
            ("devnum", "9"),
            ("bNumInterfaces", " 1\n"),
        ] {
            fs::write(device.join(key), value)?;
        }
        fs::write(intf.join("bInterfaceClass"), "ff")?;
        fs::write(intf.join("bNumEndpoints"), "08")?;
        for ep in ["04", "05", "06", "07", "08", "09", "84", "85"] {
            let ep = intf.join(format!("ep_{ep}"));
            fs::create_dir(&ep)?;
            fs::write(ep.join("bmAttributes"), "02")?;
        }
        for pid in ["02f9", "091e"] {
            fs::write(device.join("idProduct"), pid)?;
            let a = adapter_at(&device)?.unwrap();
            a.check_layout(&device)?;
            fs::write(intf.join("ep_85/bmAttributes"), "03")?;
            assert!(a.check_layout(&device).is_err());
            fs::write(intf.join("ep_85/bmAttributes"), "02")?;
            fs::write(&add, format!("045e {pid} ff\n"))?;
            fs::write(&remove, "")?;
            let probe = |rev| a.probe_integrated(&driver, &device, rev);
            assert!(probe(0x76120044).is_err());
            fs::write(&add, "")?;
            for bad in [0, u32::MAX, 0x79220001] {
                assert!(probe(bad).is_err());
            }
            symlink("/sys/bus/usb/drivers/usbfs", intf.join("driver"))?;
            assert!(probe(0x76120044).is_err());
            fs::remove_file(intf.join("driver"))?;
            fs::write(device.join("devnum"), "10")?;
            assert!(probe(0x76120044).is_err());
            fs::write(device.join("devnum"), "9")?;
            assert!(fs::read(&add)?.is_empty() && fs::read(&remove)?.is_empty());
            probe(0x76120044)?;
            assert_eq!(fs::read_to_string(&add)?, format!("045e {pid} ff\n"));
            assert_eq!(fs::read_to_string(&remove)?, format!("045e {pid}"));
            symlink(&driver, intf.join("driver"))?;
            assert!(adapter_at(&device)?.unwrap().supports_wifi());
            fs::remove_file(intf.join("driver"))?;
        }
        fs::remove_dir_all(root)
    }
}
