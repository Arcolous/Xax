//! Reconnect to this installation's saved controllers with the adapter
//! unplugged. No new invitations, key material, or writes to the USB profile.
use super::{Bonds, Mac};
use crate::session::DeviceTarget;
use std::{fs, io, path::Path};

pub(super) fn load(dir: &Path, native: Mac) -> io::Result<(Mac, Bonds)> {
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let Some(DeviceTarget::Device(mac)) = name.to_str().and_then(DeviceTarget::parse) else {
            continue;
        };
        // USB calibration always produces an address starting with 62.
        if mac[0] != 0x62 || mac == native || name != crate::hex(&mac).as_str() {
            continue;
        }
        let bonds = Bonds::load(dir, mac)?;
        if bonds.paired().is_empty() {
            continue;
        }
        if found.replace((mac, bonds)).is_some() {
            return Err(io::Error::other(
                "multiple saved Xax profiles, cannot choose one safely",
            ));
        }
    }
    found.ok_or_else(|| io::Error::other("no saved Xax adapter profile with paired controllers"))
}
