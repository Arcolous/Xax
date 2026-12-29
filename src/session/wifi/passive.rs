// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! History for a physical card and a network, independent of Xbox profiles.
//! The interface watcher is the only writer. No radio or network operations.
use super::{Bonds, Mac};
use crate::status::ChannelQuality;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_ENTRIES: usize = 48;
const MAX_AGE: u64 = 7 * 24 * 60 * 60;
const MAX_BYTES: u64 = 16 * 1024;

#[derive(Serialize, Deserialize)]
struct Entry {
    network: [u8; 16],
    channel: u8,
    quality: ChannelQuality,
    updated: u64,
}

pub(super) struct History {
    path: PathBuf,
    ssid: Vec<u8>,
    network: [u8; 16],
    entries: Vec<Entry>,
    written: Option<(u8, ChannelQuality)>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl History {
    pub fn open(radio: Mac, ssid: &[u8]) -> Option<Self> {
        Self::load(&Bonds::state_dir().ok()?, radio, ssid, now())
    }

    pub(super) fn load(dir: &Path, radio: Mac, ssid: &[u8], time: u64) -> Option<Self> {
        if !(1..=32).contains(&ssid.len()) || ssid.iter().all(|&byte| byte == 0) {
            return None;
        }
        let path = dir
            .join(crate::hex(&radio))
            .with_extension("shared-channels");
        let mut entries = match Self::read(&path) {
            Ok(rows) => rows,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => {
                eprintln!("Ignoring unreadable shared channel history: {e}");
                Vec::new()
            }
        };
        entries.retain(|row| {
            time.checked_sub(row.updated)
                .is_some_and(|age| age < MAX_AGE)
        });
        let network = openssl::sha::sha256(ssid)[..16].try_into().unwrap();
        Some(Self {
            path,
            ssid: ssid.to_vec(),
            network,
            entries,
            written: None,
        })
    }

    fn read(path: &Path) -> io::Result<Vec<Entry>> {
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let entries: Vec<Entry> = serde_json::from_reader(file.take(MAX_BYTES))?;
        if entries.len() > MAX_ENTRIES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(entries)
    }

    pub fn ssid(&self) -> &[u8] {
        &self.ssid
    }

    pub fn quality(&self, channel: u8) -> Option<ChannelQuality> {
        self.entries
            .iter()
            .find(|row| row.network == self.network && row.channel == channel)
            .map(|row| row.quality)
    }

    pub fn remember(&mut self, channel: u8, quality: ChannelQuality) {
        if self.written == Some((channel, quality)) {
            return;
        }
        self.written = Some((channel, quality));
        let time = now();
        self.entries.retain(|row| {
            (row.network != self.network || row.channel != channel)
                && time
                    .checked_sub(row.updated)
                    .is_some_and(|age| age < MAX_AGE)
        });
        self.entries.insert(
            0,
            Entry {
                network: self.network,
                channel,
                quality,
                updated: time,
            },
        );
        self.entries.truncate(MAX_ENTRIES);
        if let Err(e) = crate::bonds::replace_state_file(&self.path, |file| {
            serde_json::to_writer(file, &self.entries)?;
            Ok(())
        }) {
            eprintln!("Cannot save shared channel history: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::ChannelQuality::{Degraded, Stable};
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };

    #[test]
    fn shared_ratings_expire_and_never_touch_profiles_or_dedicated_hints() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-passive-{}", crate::hex(&salt)));
        let card = [0x62, 1, 2, 3, 4, 5];
        let ssid = b"private name\xff";
        let bonds = Bonds::load(&dir, card)?;
        fs::write(bonds.channel_path(card), "36\n")?;
        let load = |radio, network: &[u8], at| History::load(&dir, radio, network, at).unwrap();
        let mut history = load(card, ssid, now());
        assert!(!history.path.exists());
        assert!(History::load(&dir, card, b"", now()).is_none());
        history.remember(44, Stable);
        let meta = history.path.metadata()?;
        assert_eq!(meta.mode() & 0o777, 0o600);
        history.remember(44, Stable);
        assert_eq!(meta.ino(), history.path.metadata()?.ino());
        assert_eq!(load(card, ssid, now()).quality(44), Some(Stable));
        assert_eq!(load(card, b"private name", now()).quality(44), None);
        assert_eq!(load([2; 6], ssid, now()).quality(44), None);
        history.remember(44, Degraded);
        history.remember(1, Stable);
        let stored = load(card, ssid, now());
        assert_eq!(stored.entries.len(), 2);
        assert_eq!(stored.quality(44), Some(Degraded));
        assert_eq!(stored.quality(1), Some(Stable));
        let timestamp = stored.entries[0].updated;
        assert!(load(card, ssid, timestamp + MAX_AGE).entries.is_empty());
        assert_eq!(load(card, ssid, timestamp - 1).quality(1), None);
        let raw = fs::read_to_string(&history.path)?;
        assert!(!raw.contains("private name") && !raw.contains(&crate::hex(ssid)));
        assert!(!dir.join(crate::hex(&card)).exists());
        assert_eq!(fs::read_to_string(bonds.channel_path(card))?, "36\n");
        assert_eq!(super::super::saved::automatic(&dir, card)?, card);
        fs::write(&history.path, "broken")?;
        assert!(load(card, ssid, now()).entries.is_empty());
        fs::write(&history.path, vec![b' '; MAX_BYTES as usize + 1])?;
        assert!(History::read(&history.path).is_err());
        fs::remove_file(&history.path)?;
        symlink(bonds.channel_path(card), &history.path)?;
        assert!(History::read(&history.path).is_err());
        fs::remove_dir_all(dir)
    }
}
