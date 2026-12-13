//! Receiver state. Computer Wi-Fi can borrow a saved profile read-only.
use super::{Bonds, Mac};
use crate::session::DeviceTarget;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

// A tuning hint is disposable. Keep it separate from controller credentials
// so an unreadable hint can never prevent authentication or change a bond.
pub(super) struct Channel {
    path: PathBuf,
    pub last: Option<u8>,
}

impl Channel {
    pub fn load(bonds: &Bonds) -> Self {
        let path = bonds.channel_path();
        let last = Self::read(&path).unwrap_or_else(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot read the receiver channel: {e}");
            }
            None
        });
        Self { path, last }
    }

    fn read(path: &Path) -> io::Result<Option<u8>> {
        let input = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        let meta = input.metadata()?;
        if !meta.is_file() || !(1..=4).contains(&meta.len()) {
            return Ok(None);
        }
        let mut text = String::new();
        input.take(5).read_to_string(&mut text)?;
        let number = text.strip_suffix('\n').unwrap_or(&text);
        Ok(number
            .parse::<u8>()
            .ok()
            .filter(|ch| ch.to_string() == number))
    }

    // Called by the receiver watcher, never by the input thread. The radio
    // reservation serializes writers for this adapter, including across ports.
    pub fn remember(&mut self, channel: u8) {
        if channel == 0 || self.last == Some(channel) {
            return;
        }
        self.last = Some(channel);
        if let Err(e) = self.store(channel) {
            eprintln!("Cannot save receiver channel {channel}: {e}");
        }
    }

    fn store(&self, channel: u8) -> io::Result<()> {
        crate::bonds::replace_state_file(&self.path, |file| writeln!(file, "{channel}"))?;
        File::open(self.path.parent().unwrap())?.sync_all()
    }
}

pub(super) fn select(dir: &Path, native: Mac) -> io::Result<Mac> {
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
        if found.replace(mac).is_some() {
            return Err(io::Error::other(
                "multiple saved Xax profiles, cannot choose one safely",
            ));
        }
    }
    found.ok_or_else(|| io::Error::other("no saved Xax adapter profile with paired controllers"))
}
