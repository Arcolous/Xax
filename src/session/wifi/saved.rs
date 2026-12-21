//! Select one radio identity without merging or copying its credentials.
use super::{Bonds, Mac, Mode, Start, passive};
use crate::session::{DeviceTarget, ReconnectChannel};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(super) struct Writer {
    pub radio: Mac,
    pub channel: Option<Channel>,
    pub cache: Option<super::adaptive::Cache>,
    pub history: Option<passive::History>,
}

// A tuning hint is disposable. Keep it separate from controller credentials
// so an unreadable hint can never prevent authentication or change a bond.
pub(super) struct Channel {
    path: PathBuf,
    pub last: Option<u8>,
}

impl Channel {
    pub(super) fn hint(
        &self,
        bonds: &Bonds,
        radio: Mac,
        profile: Mac,
        allowed: impl Fn(u8) -> bool,
    ) -> Option<u8> {
        match self.last {
            Some(ch) if allowed(ch) => Some(ch),
            _ if radio != profile => Self::load(bonds, profile).last.filter(|&ch| allowed(ch)),
            _ => None,
        }
    }

    // The channel file always belongs to the physical radio. A borrowed
    // profile can seed the first scan, but never receives the card's writes.
    pub fn prepare(
        mode: Mode,
        start: Start,
        scan: &mut Vec<u8>,
        bonds: &Bonds,
        radio: Mac,
        profile: Mac,
    ) -> (Option<Self>, Option<ReconnectChannel>) {
        if !mode.automatic_channels() || start == Start::Triggers {
            return (None, None);
        }
        let saved = Self::load(bonds, radio);
        let reconnect = (!bonds.paired().is_empty()).then(|| {
            let hint = saved.hint(bonds, radio, profile, |ch| scan.contains(&ch));
            mode.prefer_saved(scan, hint)
        });
        if start == Start::TestWake {
            // The diagnostic verifies the same AP across one suspend cycle.
            scan.truncate(1);
        }
        ((!start.read_only()).then_some(saved), reconnect)
    }

    pub(super) fn load(bonds: &Bonds, radio: Mac) -> Self {
        let path = bonds.channel_path(radio);
        let last = Self::read(&path).unwrap_or_else(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot read the saved radio channel: {e}");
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

    // File I/O runs on the interface watcher, outside the input loop.
    pub fn remember(&mut self, channel: u8) {
        if channel == 0 || self.last == Some(channel) {
            return;
        }
        self.last = Some(channel);
        if let Err(e) = self.store(channel) {
            eprintln!("Cannot save radio channel {channel}: {e}");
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

// The guided menu can distinguish a fresh installation before it stops a
// service or creates a bond directory. Reservation rechecks the profile.
pub(super) fn has_saved(dir: &Path) -> io::Result<bool> {
    Ok(profiles(dir, None, true)?.populated.is_some())
}

#[derive(Default)]
struct Profiles {
    populated: Option<Mac>,
    empty: Option<Mac>,
    multiple_empty: bool,
}

fn profiles(dir: &Path, native: Option<Mac>, automatic: bool) -> io::Result<Profiles> {
    let mut found = Profiles::default();
    let entries = match fs::read_dir(dir) {
        Err(e) if automatic && e.kind() == io::ErrorKind::NotFound => return Ok(found),
        result => result?,
    };
    for entry in entries {
        let name = entry?.file_name();
        let Some(DeviceTarget::Device(mac)) = name.to_str().and_then(DeviceTarget::parse) else {
            continue;
        };
        // Manual --saved explicitly excludes the card's own identity.
        if mac[0] != 0x62
            || (!automatic && native == Some(mac))
            || name != crate::hex(&mac).as_str()
        {
            continue;
        }
        let bonds = Bonds::load(dir, mac)?;
        if bonds.paired().is_empty() {
            // Unpairing the last controller leaves a valid empty profile.
            // Keep that receiver's identity for the next enrollment.
            if Some(mac) != native && found.empty.replace(mac).is_some() {
                found.multiple_empty = true;
            }
        } else if found.populated.replace(mac).is_some() {
            return Err(io::Error::other(
                "multiple saved Xax profiles, cannot choose one safely",
            ));
        }
    }
    Ok(found)
}

fn profile(dir: &Path, native: Mac, automatic: bool) -> io::Result<Mac> {
    let Profiles {
        populated,
        empty,
        multiple_empty,
    } = profiles(dir, Some(native), automatic)?;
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
