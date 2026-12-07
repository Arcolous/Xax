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

pub struct Bonds {
    file: PathBuf,
    records: BTreeMap<Mac, Bond>,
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
                let entries: Vec<(Mac, Bond)> = serde_json::from_reader(input)?;
                for (mac, bond) in entries {
                    if !matches!(bond.version, 1 | 2) || records.insert(mac, bond).is_some() {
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

    pub fn invite(&mut self, mac: Mac, now: Instant) {
        self.pending = Some((mac, now + Duration::from_secs(60)));
    }

    pub fn cancel_invitation(&mut self, now: Instant) -> Option<Mac> {
        let (mac, until) = self.pending.take()?;
        (now < until).then_some(mac)
    }

    pub fn admits(&self, mac: Mac, now: Instant) -> bool {
        self.records.contains_key(&mac) || self.invited(mac, now)
    }

    fn invited(&self, mac: Mac, now: Instant) -> bool {
        self.pending
            .is_some_and(|(peer, until)| peer == mac && now < until)
    }

    pub fn authorize(&mut self, mac: Mac, bond: Bond, now: Instant) -> io::Result<bool> {
        if let Some(previous) = self.records.get(&mac) {
            if previous == &bond {
                if self.invited(mac, now) {
                    self.pending = None;
                }
                return Ok(true);
            }
            if bond.version < previous.version {
                return Ok(false);
            }
        }
        if !self.invited(mac, now) {
            return Ok(false);
        }
        let mut updated = self.records.clone();
        updated.insert(mac, bond);
        self.commit(updated, mac)?;
        Ok(true)
    }

    pub fn paired(&self) -> &BTreeMap<Mac, Bond> {
        &self.records
    }

    pub fn forget(&mut self, mac: Mac) -> io::Result<()> {
        let mut updated = self.records.clone();
        updated.remove(&mac);
        self.commit(updated, mac)
    }

    fn commit(&mut self, updated: BTreeMap<Mac, Bond>, mac: Mac) -> io::Result<()> {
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
        if self.pending.is_some_and(|(peer, _)| peer == mac) {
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
        Self {
            file: PathBuf::new(),
            records: peers.into_iter().map(|mac| (mac, bond)).collect(),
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
        // A failed write must not revoke a working controller or its invitation.
        fs::create_dir(b.file.with_extension("new"))?;
        assert!(b.forget(mac).is_err());
        assert!(b.invited(mac, now));
        assert!(b.authorize(mac, bond, now)?);
        assert!(Bonds::load(&dir, [4; 6])?.admits(mac, now));
        let alias = dir.join(crate::hex(&[8; 6]));
        std::os::unix::fs::symlink(&b.file, alias)?;
        assert!(Bonds::load(&dir, [8; 6]).is_err());
        fs::write(&b.file, b"invalid")?;
        assert!(Bonds::load(&dir, [4; 6]).is_err());
        fs::remove_dir_all(dir)
    }
}
