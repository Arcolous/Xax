// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Read sysfs once, retaining only identifiers needed for policy and reporting.
use super::{Bus, Device};
use std::{fs, path::Path};

impl Device {
    pub fn read(device: &Path) -> Self {
        let link = |name| {
            device
                .join(name)
                .read_link()
                .ok()?
                .file_name()?
                .to_str()
                .map(str::to_owned)
        };
        let driver = link("driver");
        // Follow the sysfs link before going up from a USB interface
        // to its parent device. Path::parent would remove the link itself.
        let (bus, vendor, product) = match link("subsystem").as_deref() {
            Some("usb") => (Some(Bus::Usb), "../idVendor", "../idProduct"),
            Some("pci") => (Some(Bus::Pci), "vendor", "device"),
            _ => (None, "vendor", "device"),
        };
        let read = |name| {
            fs::read_to_string(device.join(name))
                .ok()
                .map(|v| v.trim().to_owned())
        };
        Self {
            driver,
            bus,
            vendor: read(vendor),
            product: read(product),
        }
    }

    // Keep the PCI guard even when only the two attributes are
    // readable. Never treat USB parent IDs as PCI.
    pub(super) fn pci_id(&self) -> Option<(&str, &str)> {
        if self.bus == Some(Bus::Usb) {
            return None;
        }
        Some((
            self.vendor.as_deref()?.strip_prefix("0x")?,
            self.product.as_deref()?.strip_prefix("0x")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io, os::unix::fs::symlink};

    #[test]
    fn usb_ids_come_from_the_real_parent_and_cannot_match_a_pci_rule() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-usb-card-XXXXXX")?;
        let parent = dir.join("usb");
        let interface = parent.join("interface");
        fs::create_dir_all(&interface)?;
        symlink("../../bus/usb", interface.join("subsystem"))?;
        symlink("usb/interface", dir.join("device"))?;
        fs::write(parent.join("idVendor"), "0x14c3\n")?;
        fs::write(parent.join("idProduct"), "0x0616\n")?;
        let device = Device::read(&dir.join("device"));
        assert_eq!(device.bus, Some(Bus::Usb));
        assert_eq!(device.vendor.as_deref(), Some("0x14c3"));
        assert_eq!(device.product.as_deref(), Some("0x0616"));
        assert_eq!(device.pci_id(), None);
        fs::remove_dir_all(dir)
    }
}
