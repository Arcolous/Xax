//! Select one radio identity without merging or copying its credentials.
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
    profile(dir, native, false)
}

pub(super) fn automatic(dir: &Path, native: Mac) -> io::Result<Mac> {
    profile(dir, native, true)
}

fn profile(dir: &Path, native: Mac, automatic: bool) -> io::Result<Mac> {
    let entries = match fs::read_dir(dir) {
        Err(e) if automatic && e.kind() == io::ErrorKind::NotFound => return Ok(native),
        result => result?,
    };
    let mut populated = None;
    let mut empty = None;
    let mut multiple_empty = false;
    for entry in entries {
        let name = entry?.file_name();
        let Some(DeviceTarget::Device(mac)) = name.to_str().and_then(DeviceTarget::parse) else {
            continue;
        };
        // Manual --saved explicitly excludes the card's own identity.
        if mac[0] != 0x62 || (!automatic && mac == native) || name != crate::hex(&mac).as_str() {
            continue;
        }
        let bonds = Bonds::load(dir, mac)?;
        if bonds.paired().is_empty() {
            // Unpairing the last controller leaves a valid empty profile.
            // Keep that receiver's identity for the next enrollment.
            if automatic && mac != native && empty.replace(mac).is_some() {
                multiple_empty = true;
            }
        } else if populated.replace(mac).is_some() {
            return Err(io::Error::other(
                "multiple saved Xax profiles, cannot choose one safely",
            ));
        }
    }
    match populated {
        Some(mac) => Ok(mac),
        None if !automatic => Err(io::Error::other(
            "no saved Xax adapter profile with paired controllers",
        )),
        None if multiple_empty => Err(io::Error::other(
            "multiple empty Xax profiles, cannot choose one safely",
        )),
        None => Ok(empty.unwrap_or(native)),
    }
}
