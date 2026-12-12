//! Reconnect to this installation's saved controllers with the adapter
//! unplugged. No new invitations, key material, or writes to the USB profile.
use super::{Bonds, Mac};
use crate::{session::DeviceTarget, usb};
use std::{
    fs, io,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    },
    path::Path,
};

pub(super) fn require_unplugged() -> io::Result<()> {
    if !usb::adapters()?.is_empty() {
        return Err(io::Error::other(
            "unplug the Xbox Wireless Adapter before using --saved",
        ));
    }
    Ok(())
}

// Reserve the saved profile even across different Wi-Fi interfaces. Unlike a
// file lock this doesn't require opening anything in the bond store for write.
pub(super) fn reserve() -> io::Result<UnixDatagram> {
    require_unplugged()?;
    UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(b"xax.wifi.saved")?)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot reserve the saved profile: {e}")))
}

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
