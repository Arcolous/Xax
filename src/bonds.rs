//! Each pairing window authorizes one new credential. A radio address only
//! selects a candidate record, never sufficient proof of a reconnect.
use crate::wire::Mac;
use nix::unistd::Uid;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bond {
    pub version: u8,
    pub fingerprint: [u8; 32],
    pub vendor: u16,
    pub product: u16,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct SavedDevice {
    #[serde(flatten)]
    pub bond: Bond,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
}

pub fn validate_name(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 64
        || name.trim() != name
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(io::Error::other(
            "expected a printable name of 1–64 bytes without surrounding whitespace",
        ));
    }
    Ok(())
}

pub struct Bonds {
    file: PathBuf,
    records: BTreeMap<Mac, SavedDevice>,
    pending: Option<(Mac, Instant)>,
}

impl Bonds {
    pub fn open(adapter: Mac) -> io::Result<Self> {
        let dir = if Uid::effective().is_root() {
            PathBuf::from("/var/lib/xax-bonds")
        } else {
            std::env::home_dir()
                .ok_or_else(|| io::Error::other("missing home directory"))?
                .join(".local/state/xax")
        };
        Self::load(&dir, adapter)
    }

    pub(crate) fn load(dir: &Path, adapter: Mac) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != Uid::effective().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("unsafe Xax bond directory"));
        }
        let file = dir.join(crate::hex(&adapter));
        let mut records = BTreeMap::new();
        match OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&file)
        {
            Ok(input) => {
                let meta = input.metadata()?;
                if !meta.is_file()
                    || meta.uid() != Uid::effective().as_raw()
                    || meta.mode() & 0o077 != 0
                {
                    return Err(io::Error::other("unsafe Xax bond file"));
                }
                let entries: Vec<(Mac, SavedDevice)> = serde_json::from_reader(input)?;
                for (mac, device) in entries {
                    if let Some(name) = &device.nickname {
                        validate_name(name)?;
                    }
                    if !matches!(device.bond.version, 1 | 2)
                        || records.insert(mac, device).is_some()
                    {
                        return Err(io::Error::other("invalid controller bond"));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(Self {
            file,
            records,
            pending: None,
        })
    }

    pub fn invite(&mut self, mac: Mac, now: Instant) -> Instant {
        let until = now + Duration::from_secs(60);
        self.pending = Some((mac, until));
        until
    }

    pub fn cancel_invitation(&mut self, now: Instant) -> Option<Mac> {
        let (mac, until) = self.pending.take()?;
        (now < until).then_some(mac)
    }

    pub fn admits(&self, mac: Mac, now: Instant) -> bool {
        self.records.contains_key(&mac) || self.invited(mac, now)
    }

    pub fn invited(&self, mac: Mac, now: Instant) -> bool {
        self.pending
            .is_some_and(|(peer, until)| peer == mac && now < until)
    }

    pub fn authorize(&mut self, mac: Mac, bond: Bond, now: Instant) -> io::Result<bool> {
        if let Some(previous) = self.records.get(&mac) {
            if previous.bond == bond {
                if self.invited(mac, now) {
                    self.pending = None;
                }
                return Ok(true);
            }
            if bond.version < previous.bond.version {
                return Ok(false);
            }
        }
        if !self.invited(mac, now) {
            return Ok(false);
        }
        let mut updated = self.records.clone();
        updated.insert(
            mac,
            SavedDevice {
                bond,
                nickname: None,
            },
        );
        self.commit(updated, Some(mac))?;
        Ok(true)
    }

    pub fn nickname(&self, mac: Mac) -> Option<&str> {
        self.records.get(&mac)?.nickname.as_deref()
    }

    pub fn credential(&self, mac: Mac) -> Option<Bond> {
        self.records.get(&mac).map(|device| device.bond)
    }

    pub fn paired(&self) -> &BTreeMap<Mac, SavedDevice> {
        &self.records
    }

    pub fn forget(&mut self, mac: Mac) -> io::Result<()> {
        let mut updated = self.records.clone();
        updated.remove(&mac);
        self.commit(updated, Some(mac))
    }

    pub fn rename(&mut self, mac: Mac, name: Option<&str>) -> io::Result<()> {
        if let Some(name) = name {
            validate_name(name)?;
        }
        if self
            .records
            .get(&mac)
            .is_some_and(|d| d.nickname.as_deref() == name)
        {
            return Ok(());
        }
        let mut updated = self.records.clone();
        let device = updated
            .get_mut(&mac)
            .ok_or_else(|| io::Error::other("device is not paired"))?;
        device.nickname = name.map(str::to_owned);
        self.commit(updated, None)
    }

    fn commit(
        &mut self,
        updated: BTreeMap<Mac, SavedDevice>,
        cancel: Option<Mac>,
    ) -> io::Result<()> {
        let tmp = self.file.with_extension("new");
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&tmp)?;
        serde_json::to_writer(&mut out, &updated.iter().collect::<Vec<_>>())?;
        out.flush()?;
        out.sync_all()?;
        fs::rename(tmp, &self.file)?;
        // The rename is visible even if syncing the directory fails.
        self.records = updated;
        if self.pending.is_some_and(|(peer, _)| Some(peer) == cancel) {
            self.pending = None;
        }
        File::open(self.file.parent().unwrap())?.sync_all()
    }

    #[cfg(test)]
    pub fn fixture(peers: impl IntoIterator<Item = Mac>) -> Self {
        let bond = Bond {
            version: 2,
            fingerprint: [1; 32],
            vendor: 0x045e,
            product: 0x02d1,
        };
        let device = SavedDevice {
            bond,
            nickname: None,
        };
        Self {
            file: PathBuf::new(),
            records: peers.into_iter().map(|mac| (mac, device.clone())).collect(),
            pending: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn enrollment_is_expiring_scoped_persistent_and_rejects_downgrades() -> io::Result<()> {
        let now = Instant::now();
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!(
            "xax-bonds-{}-{}",
            std::process::id(),
            crate::hex(&salt)
        ));
        let mac = [2; 6];
        let bond = Bond {
            version: 2,
            fingerprint: [7; 32],
            vendor: 0x045e,
            product: 0x02ea,
        };
        let mut b = Bonds::load(&dir, [4; 6])?;
        assert!(!b.admits(mac, now));
        assert!(!b.authorize(mac, bond, now)?);
        b.invite(mac, now);
        assert!(!b.authorize([6; 6], bond, now)?);
        assert!(!b.authorize(mac, bond, now + Duration::from_secs(60))?);
        b.invite(mac, now);
        assert!(b.authorize(mac, bond, now)?);
        assert!(b.pending.is_none());
        assert!(!Bonds::load(&dir, [8; 6])?.admits(mac, now));
        let mut b = Bonds::load(&dir, [4; 6])?;
        assert!(b.authorize(mac, bond, now)?);
        assert!(!b.authorize(
            mac,
            Bond {
                fingerprint: [9; 32],
                ..bond
            },
            now
        )?);
        assert!(!b.authorize(
            mac,
            Bond {
                product: 0x02d1,
                ..bond
            },
            now
        )?);
        b.invite(mac, now);
        assert!(!b.authorize(mac, Bond { version: 1, ..bond }, now)?);
        b.rename(mac, Some("Player One"))?;
        assert!(b.invited(mac, now));
        // A failed write must not revoke a working controller or its invitation.
        fs::create_dir(b.file.with_extension("new"))?;
        b.rename(mac, Some("Player One"))?; // No write for an unchanged name.
        assert!(b.rename(mac, Some("New name")).is_err());
        assert_eq!(b.paired()[&mac].nickname.as_deref(), Some("Player One"));
        assert!(b.forget(mac).is_err());
        assert!(b.invited(mac, now));
        assert!(b.authorize(mac, bond, now)?);
        assert!(Bonds::load(&dir, [4; 6])?.admits(mac, now));
        fs::remove_dir(b.file.with_extension("new"))?;
        b.invite(mac, now);
        assert!(b.authorize(
            mac,
            Bond {
                fingerprint: [8; 32],
                ..bond
            },
            now
        )?);
        assert_eq!(Bonds::load(&dir, [4; 6])?.nickname(mac), None);
        let alias = dir.join(crate::hex(&[8; 6]));
        std::os::unix::fs::symlink(&b.file, alias)?;
        assert!(Bonds::load(&dir, [8; 6]).is_err());
        fs::write(&b.file, b"invalid")?;
        assert!(Bonds::load(&dir, [4; 6]).is_err());
        fs::remove_dir_all(dir)
    }
}
