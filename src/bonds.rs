// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Each pairing window authorizes one new credential. A radio address only
//! selects a candidate record, never sufficient proof of a reconnect.
use crate::{trust::Issuer, wire::Mac};
use nix::unistd::Uid;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, File, OpenOptions},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bond {
    #[serde(default)]
    pub issuer: Issuer,
    pub version: u8,
    pub fingerprint: [u8; 32],
    pub vendor: u16,
    pub product: u16,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDevice {
    #[serde(flatten)]
    pub bond: Bond,
    // Separate disposable Wi-Fi preferences across enrollments, including
    // re-pairing the same physical controller on a different radio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) enrolled_at: Option<std::time::SystemTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nickname: Option<String>,
    #[serde(default)]
    pub rumble_disabled: bool,
    #[serde(default)]
    pub keep_awake_disabled: bool,
    // None on a user-approved key means off, ask on first Chatpad detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatpad: Option<bool>,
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
    pub global_rumble: bool,
    rumble_read_failed: bool,
    pub(crate) rumble_revision: u64,
    records: BTreeMap<Mac, SavedDevice>,
    pending: Option<(Mac, Instant)>,
}

// Each writer holds this radio's reservation. Commit the file first so
// callers can update in-memory state before syncing the containing directory.
pub(crate) fn replace_state_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let tmp = path.with_added_extension("new");
    let mut out = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .mode(0o600)
        .open(&tmp)?;
    let meta = out.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != Uid::effective().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe Xax temporary file"));
    }
    out.set_len(0)?;
    write(&mut out)?;
    out.sync_all()?;
    fs::rename(tmp, path)
}

impl Bonds {
    pub fn open(adapter: Mac) -> io::Result<Self> {
        Self::load(&Self::state_dir()?, adapter)
    }

    pub(crate) fn state_dir() -> io::Result<PathBuf> {
        let dir = if Uid::effective().is_root() {
            PathBuf::from("/var/lib/xax-bonds")
        } else {
            std::env::home_dir()
                .ok_or_else(|| io::Error::other("missing home directory"))?
                .join(".local/state/xax")
        };
        Ok(dir)
    }

    fn prepare_dir(dir: &Path) -> io::Result<()> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let meta = dir.symlink_metadata()?;
        if !meta.is_dir() || meta.uid() != Uid::effective().as_raw() || meta.mode() & 0o077 != 0 {
            return Err(io::Error::other("unsafe Xax bond directory"));
        }
        Ok(())
    }

    // All adapter services for this user share one switch. Creating or
    // removing the marker is atomic even with concurrent CLI invocations.
    const MUTE: &str = "rumble-off";

    pub fn set_offline_rumble(enabled: bool) -> io::Result<()> {
        let dir = Self::state_dir()?;
        Self::write_global_rumble(&dir, enabled)
    }

    pub fn set_global_rumble(&mut self, enabled: bool) -> io::Result<()> {
        Self::write_global_rumble(self.file.parent().unwrap(), enabled)?;
        self.observe_rumble(Ok(!enabled));
        Ok(())
    }

    fn write_global_rumble(dir: &Path, enabled: bool) -> io::Result<()> {
        Self::prepare_dir(dir)?;
        let marker = dir.join(Self::MUTE);
        let result = if enabled {
            fs::remove_file(marker)
        } else {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(marker)
                .map(drop)
        };
        match result {
            Err(e) if enabled && e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if !enabled && e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
            other => other?,
        }
        File::open(dir)?.sync_all()
    }

    pub(crate) fn mute_marker(&self) -> PathBuf {
        self.file.with_file_name(Self::MUTE)
    }

    pub fn refresh_global_rumble(&mut self) {
        self.observe_rumble(self.mute_marker().try_exists());
    }

    pub(crate) fn observe_rumble(&mut self, muted: io::Result<bool>) {
        // A periodic read submitted before this observation is now stale.
        self.rumble_revision = self.rumble_revision.wrapping_add(1);
        // Keep the last known setting and warn once per outage, even when polled.
        match muted {
            Ok(muted) => {
                self.global_rumble = !muted;
                self.rumble_read_failed = false;
            }
            Err(e) if !self.rumble_read_failed => {
                self.rumble_read_failed = true;
                let state = if self.global_rumble { "on" } else { "off" };
                eprintln!("Could not read the global rumble setting: {e}. Keeping rumble {state}.");
            }
            Err(_) => {}
        }
    }

    pub(crate) fn load(dir: &Path, adapter: Mac) -> io::Result<Self> {
        Self::prepare_dir(dir)?;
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
        let mut bonds = Self {
            file,
            // Stay muted until the first successful read.
            global_rumble: false,
            rumble_read_failed: false,
            rumble_revision: 0,
            records,
            pending: None,
        };
        bonds.refresh_global_rumble();
        Ok(bonds)
    }

    pub fn invite(&mut self, mac: Mac, now: Instant) -> Instant {
        let until = now + Duration::from_secs(60);
        self.pending = Some((mac, until));
        until
    }

    pub fn cancel_invitation(&mut self) {
        self.pending = None;
    }

    pub fn admits(&self, mac: Mac, now: Instant) -> bool {
        self.records.contains_key(&mac) || self.invited(mac, now)
    }

    pub fn invited(&self, mac: Mac, now: Instant) -> bool {
        self.pending
            .is_some_and(|(peer, until)| peer == mac && now < until)
    }

    pub fn authorize(&mut self, mac: Mac, bond: Bond, now: Instant) -> io::Result<bool> {
        if self.credential(mac) == Some(bond) {
            if self.invited(mac, now) {
                self.pending = None;
            }
            return Ok(true);
        }
        if bond.issuer != Issuer::Microsoft || !self.can_enroll(mac, bond, now) {
            return Ok(false);
        }
        self.save_new(mac, bond)?;
        Ok(true)
    }

    fn can_enroll(&self, mac: Mac, bond: Bond, now: Instant) -> bool {
        self.invited(mac, now)
            && self
                .credential(mac)
                .is_none_or(|old| old != bond && bond.version >= old.version)
    }

    pub fn needs_approval(&self, mac: Mac, bond: Bond, now: Instant) -> bool {
        bond.issuer == Issuer::Unknown && self.can_enroll(mac, bond, now)
    }

    pub fn approve(&mut self, mac: Mac, bond: Bond, now: Instant) -> io::Result<()> {
        if !self.needs_approval(mac, bond, now) {
            return Err(io::Error::other("device approval expired"));
        }
        self.save_new(mac, bond)
    }

    fn save_new(&mut self, mac: Mac, bond: Bond) -> io::Result<()> {
        let mut updated = self.records.clone();
        updated.insert(
            mac,
            SavedDevice {
                bond,
                enrolled_at: Some(std::time::SystemTime::now()),
                nickname: None,
                rumble_disabled: false,
                keep_awake_disabled: false,
                chatpad: None,
            },
        );
        self.commit(updated, Some(mac))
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

    // The physical radio may be using another adapter's pairing identity.
    pub fn channel_path(&self, radio: Mac) -> PathBuf {
        self.file
            .with_file_name(crate::hex(&radio))
            .with_extension("channel")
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
        self.update_device(mac, |device| device.nickname = name.map(str::to_owned))
    }

    pub fn set_rumble(&mut self, mac: Mac, enabled: bool) -> io::Result<()> {
        self.update_device(mac, |device| device.rumble_disabled = !enabled)
    }

    pub fn set_keep_awake(&mut self, mac: Mac, enabled: bool) -> io::Result<()> {
        self.update_device(mac, |device| device.keep_awake_disabled = !enabled)
    }

    pub fn set_chatpad(&mut self, mac: Mac, enabled: bool) -> io::Result<()> {
        if !self
            .credential(mac)
            .is_some_and(|b| b.issuer == Issuer::Unknown)
        {
            return Err(io::Error::other(
                "Chatpad permission applies only to user-approved devices",
            ));
        }
        self.update_device(mac, |device| device.chatpad = Some(enabled))
    }

    pub fn rumble_enabled(&self, mac: Mac) -> bool {
        self.global_rumble && !self.records.get(&mac).is_some_and(|d| d.rumble_disabled)
    }

    pub fn keep_awake_enabled(&self, mac: Mac) -> bool {
        !self
            .records
            .get(&mac)
            .is_some_and(|d| d.keep_awake_disabled)
    }

    fn update_device(&mut self, mac: Mac, edit: impl FnOnce(&mut SavedDevice)) -> io::Result<()> {
        let device = self
            .records
            .get(&mac)
            .ok_or_else(|| io::Error::other("device is not paired"))?;
        let mut changed = device.clone();
        edit(&mut changed);
        if changed == *device {
            return Ok(());
        }
        let mut updated = self.records.clone();
        updated.insert(mac, changed);
        self.commit(updated, None)
    }

    fn commit(
        &mut self,
        updated: BTreeMap<Mac, SavedDevice>,
        cancel: Option<Mac>,
    ) -> io::Result<()> {
        replace_state_file(&self.file, |out| {
            serde_json::to_writer(out, &updated.iter().collect::<Vec<_>>())?;
            Ok(())
        })?;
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
            issuer: crate::trust::Issuer::Microsoft,
            version: 2,
            fingerprint: [1; 32],
            vendor: 0x045e,
            product: 0x02d1,
        };
        let device = SavedDevice {
            bond,
            enrolled_at: None,
            nickname: None,
            rumble_disabled: false,
            keep_awake_disabled: false,
            chatpad: None,
        };
        Self {
            file: PathBuf::new(),
            global_rumble: true,
            rumble_read_failed: false,
            rumble_revision: 0,
            records: peers.into_iter().map(|mac| (mac, device.clone())).collect(),
            pending: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_pairings_keep_microsoft_trust_and_cannot_be_used_as_local_keys() -> io::Result<()> {
        let mac = [2; 6];
        let mut bonds = Bonds::fixture([mac]);
        let mut legacy = serde_json::to_value(&bonds.paired()[&mac])?;
        let fields = legacy.as_object_mut().unwrap();
        fields.remove("issuer");
        fields.remove("keep_awake_disabled");
        let saved: SavedDevice = serde_json::from_value(legacy)?;
        assert_eq!(saved.bond.issuer, Issuer::Microsoft);
        assert!(saved.chatpad.is_none());
        assert!(!saved.keep_awake_disabled);
        let now = Instant::now();
        assert!(bonds.authorize(mac, saved.bond, now)?);
        let local = Bond {
            issuer: Issuer::Unknown,
            ..saved.bond
        };
        assert!(!bonds.authorize(mac, local, now)?);
        assert!(!bonds.needs_approval(mac, local, now));
        assert!(bonds.approve(mac, local, now).is_err());
        assert!(bonds.set_chatpad(mac, true).is_err());
        bonds.invite(mac, now);
        assert!(!bonds.needs_approval(
            mac,
            Bond {
                version: 1,
                ..local
            },
            now
        ));
        assert!(
            bonds
                .approve(mac, local, now + Duration::from_secs(60))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn unreadable_rumble_marker_preserves_last_setting_until_recovery() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-rumble-{}", crate::hex(&salt)));
        let marker = dir.join(Bonds::MUTE);
        let mut running = Bonds::load(&dir, [4; 6])?;
        assert!(running.global_rumble);
        // A self-referencing symlink makes the metadata lookup fail even as root.
        std::os::unix::fs::symlink(Bonds::MUTE, &marker)?;
        let mut starting = Bonds::load(&dir, [6; 6])?;
        assert!(!starting.global_rumble);
        running.refresh_global_rumble();
        assert!(running.global_rumble);
        fs::remove_file(&marker)?;
        starting.refresh_global_rumble();
        assert!(starting.global_rumble);
        running.set_global_rumble(false)?;
        fs::remove_file(&marker)?;
        std::os::unix::fs::symlink(Bonds::MUTE, &marker)?;
        running.refresh_global_rumble();
        assert!(!running.global_rumble);
        fs::remove_file(marker)?;
        running.refresh_global_rumble();
        assert!(running.global_rumble);
        fs::remove_dir(dir)
    }

    #[test]
    fn global_rumble_is_shared_and_preserves_device_settings() -> io::Result<()> {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-rumble-{}", crate::hex(&salt)));
        let mac = [2; 6];
        let mut first = Bonds::load(&dir, [4; 6])?;
        let mut second = Bonds::load(&dir, [6; 6])?;
        let now = Instant::now();
        let bond = Bonds::fixture([mac]).credential(mac).unwrap();
        first.invite(mac, now);
        assert!(first.authorize(mac, bond, now)?);
        assert!(first.rumble_enabled(mac));
        first.set_rumble(mac, false)?;
        first.rename(mac, Some("Blue"))?;
        for _ in 0..2 {
            first.set_global_rumble(false)?;
        }
        second.refresh_global_rumble();
        assert!(!second.global_rumble);
        let mut first = Bonds::load(&dir, [4; 6])?;
        assert!(!first.global_rumble);
        assert_eq!(first.nickname(mac), Some("Blue"));
        first.set_rumble(mac, true)?;
        assert!(!first.rumble_enabled(mac));
        first.set_rumble(mac, false)?;
        for _ in 0..2 {
            second.set_global_rumble(true)?;
        }
        second.refresh_global_rumble();
        assert!(second.global_rumble);
        let mut first = Bonds::load(&dir, [4; 6])?;
        assert!(first.global_rumble && !first.rumble_enabled(mac));
        fs::create_dir(first.file.with_extension("new"))?;
        first.set_rumble(mac, false)?;
        assert!(first.set_rumble(mac, true).is_err());
        assert!(!first.rumble_enabled(mac));
        fs::remove_dir_all(dir)
    }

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
            issuer: crate::trust::Issuer::Microsoft,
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
