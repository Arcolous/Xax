//! Disposable radio hints. Only the interface watcher writes these, never
//! the input loop. A first encrypted connection supplies a witness, not
//! a preference. A different controller cannot confirm that witness.
use super::{Mode, Observation, Profile, Reply, Tx, hardware};
use crate::session::wifi::{Bonds, Mac, Plan};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Witness {
    signature: [u8; 32],
    reply: Reply,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Working {
    signature: [u8; 32],
    profile: Profile,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    hardware: [u8; 32],
    working: Option<Working>,
    pending: Vec<Witness>,
}

impl Record {
    fn signature(&self, peer: Mac, profile: Profile) -> io::Result<[u8; 32]> {
        // A reconnect normally has no pairing exchange.
        Ok(openssl::sha::sha256(&serde_json::to_vec(&(
            self.hardware,
            peer,
            profile.go,
            profile.channel,
            profile.down,
            profile.tx,
        ))?))
    }
}

pub(in crate::session::wifi) struct Cache {
    path: PathBuf,
    record: Record,
}

fn fingerprint(device: &Path, caps: hardware::TxCapabilities) -> Option<[u8; 32]> {
    let card = hardware::Device::read(device);
    let read = |name: &str| fs::read_to_string(device.join(name)).ok();
    // Many drivers do not publish a firmware revision. Scope their hints
    // to one boot so a firmware update cannot silently inherit them.
    let firmware = read("firmware_version").filter(|s| !s.trim().is_empty());
    let boot = if firmware.is_none() {
        Some(fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?)
    } else {
        None
    };
    let values = (
        1,
        card.driver?,
        card.bus,
        card.vendor,
        card.product,
        device
            .parent()
            .and_then(|phy| fs::read_to_string(phy.join("macaddress")).ok()),
        read("driver/module/version"),
        read("driver/module/srcversion"),
        fs::read_to_string("/proc/sys/kernel/osrelease").ok()?,
        firmware,
        boot,
        caps,
    );
    Some(openssl::sha::sha256(&serde_json::to_vec(&values).ok()?))
}

impl Cache {
    pub(in crate::session::wifi) fn open(plan: &Plan, native: Mac, bonds: &Bonds) -> Option<Self> {
        let mode = match plan.mode {
            Mode::Dedicated(None) => "dedicated",
            Mode::Dedicated(Some(_)) => "fixed",
            Mode::Share => "shared",
            Mode::Independent => "independent",
            Mode::Receiver { .. } => return None,
        };
        let device = PathBuf::from(format!("/sys/class/ieee80211/phy{}/device", plan.phy));
        let hardware = fingerprint(&device, plan.tx)?;
        let path = bonds
            .channel_path(native)
            .with_extension(format!("wifi-{mode}.json"));
        Some(Self::load(path, hardware))
    }

    fn load(path: PathBuf, hardware: [u8; 32]) -> Self {
        let read = || -> Option<Record> {
            let file = File::options()
                .read(true)
                .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                .open(&path)
                .ok()?;
            let meta = file.metadata().ok()?;
            if !meta.is_file() || meta.len() > 4096 {
                return None;
            }
            let record: Record = serde_json::from_reader(file.take(4097)).ok()?;
            (record.hardware == hardware
                && record.pending.len() <= usize::from(crate::session::MAX_SLOTS))
            .then_some(record)
        };
        let record = read().unwrap_or(Record {
            hardware,
            working: None,
            pending: Vec::new(),
        });
        Self { path, record }
    }

    pub(in crate::session::wifi) fn preferred(
        &self,
        scan: &[u8],
        caps: hardware::TxCapabilities,
    ) -> Option<Profile> {
        Some(self.record.working.as_ref()?.profile).filter(|p| {
            scan.contains(&p.channel)
                && (p.tx != Tx::Uapsd || (caps.new_station && caps.ap_uapsd))
                && (p.reply == Reply::Ap
                    || caps.basic_rates[super::super::pairing::band(p.channel)])
                && (p.reply != Reply::Prepared || caps.new_station)
        })
    }

    pub(in crate::session::wifi) fn controller(&self, bonds: &Bonds) -> Option<Mac> {
        let working = self.record.working.as_ref()?;
        bonds.paired().keys().copied().find(|&mac| {
            self.record.signature(mac, working.profile).ok() == Some(working.signature)
        })
    }

    pub(in crate::session::wifi) fn remember(&mut self, observations: Vec<Observation>) {
        if observations.is_empty() {
            return;
        }
        if let Err(e) = self.store(observations) {
            eprintln!("Cannot save Wi-Fi settings: {e}");
        }
    }

    fn store(&mut self, observations: Vec<Observation>) -> io::Result<()> {
        let record = &mut self.record;
        let mut changed = false;
        for Observation {
            peer,
            mut profile,
            reply_confirmed,
        } in observations
        {
            // A reconnect has no pairing exchange. Retain the unambiguous
            // reply from enrollment when the same link settings work again.
            let signature = record.signature(peer, profile)?;
            if let Some(i) = record.pending.iter().position(|w| w.signature == signature) {
                let previous = record.pending.remove(i);
                if !reply_confirmed {
                    profile.reply = previous.reply;
                }
                record.working = Some(Working { signature, profile });
            } else if record.working.as_ref().is_some_and(|w| {
                w.signature == signature && (!reply_confirmed || w.profile == profile)
            }) {
                continue;
            } else {
                if record.pending.len() == usize::from(crate::session::MAX_SLOTS) {
                    record.pending.remove(0);
                }
                record.pending.push(Witness {
                    signature,
                    reply: profile.reply,
                });
            }
            changed = true;
        }
        if changed {
            crate::bonds::replace_state_file(&self.path, |f| {
                Ok(serde_json::to_writer(f, &record)?)
            })?;
            File::open(self.path.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::wifi::hardware::tests::FULL_TX;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn a_reconnect_confirms_the_same_controller_and_settings_across_processes() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-hints-XXXXXX")?;
        let path = dir.join("card.json");
        let load = || Cache::load(path.clone(), [1; 32]);
        let hint = || load().preferred(&[1, 36], FULL_TX);
        let profile = Profile {
            go: true,
            down: true,
            channel: 36,
            tx: Tx::Uapsd,
            reply: Reply::Monitor,
        };
        let first = Observation {
            peer: [2; 6],
            profile,
            reply_confirmed: true,
        };
        load().store(vec![first])?;
        assert_eq!(hint(), None);
        let reconnect = Observation {
            reply_confirmed: false,
            profile: Profile {
                reply: Reply::Ap,
                ..profile
            },
            ..first
        };
        load().store(vec![
            Observation {
                peer: [4; 6],
                ..reconnect
            },
            Observation {
                profile: Profile {
                    channel: 1,
                    ..profile
                },
                ..first
            },
        ])?;
        assert_eq!(hint(), None);
        load().store(vec![reconnect])?;
        assert_eq!(hint(), Some(profile));
        assert_eq!(load().controller(&Bonds::fixture([[4; 6]])), None);
        assert_eq!(
            load().controller(&Bonds::fixture([[2; 6], [4; 6]])),
            Some([2; 6])
        );
        // A newly verified route can supersede an existing working profile
        // when a plain reconnect still reports the old preference.
        let changed = Observation {
            reply_confirmed: true,
            ..reconnect
        };
        load().store(vec![changed])?;
        assert_eq!(hint(), Some(profile));
        load().store(vec![Observation {
            reply_confirmed: false,
            ..first
        }])?;
        assert_eq!(hint(), Some(changed.profile));
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(load().preferred(&[1], FULL_TX), None);
        assert_eq!(
            load().preferred(&[36], hardware::TxCapabilities::default()),
            None
        );
        assert_eq!(
            Cache::load(path.clone(), [3; 32]).preferred(&[36], FULL_TX),
            None
        );
        let linked = dir.join("linked");
        symlink(&path, &linked)?;
        assert!(Cache::load(linked, [1; 32]).record.working.is_none());
        for contents in [vec![0; 4097], b"{invalid".to_vec()] {
            fs::write(&path, contents)?;
            assert_eq!(hint(), None);
        }
        fs::remove_dir_all(dir)
    }

    #[test]
    fn hardware_driver_firmware_and_capability_changes_invalidate_preferences() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-id-XXXXXX")?;
        let id = || fingerprint(&dir, FULL_TX).unwrap();
        assert!(fingerprint(&dir, FULL_TX).is_none());
        symlink("../driver-one", dir.join("driver"))?;
        let initial = id();
        assert_eq!(id(), initial);
        fs::write(dir.join("firmware_version"), "1.0")?;
        let firmware = id();
        assert_ne!(firmware, initial);
        fs::write(dir.join("firmware_version"), "1.1")?;
        assert_ne!(id(), firmware);
        let current = id();
        fs::write(dir.join("device"), "0x0001")?;
        assert_ne!(id(), current);
        let current = id();
        fs::remove_file(dir.join("driver"))?;
        symlink("../driver-two", dir.join("driver"))?;
        assert_ne!(id(), current);
        assert_ne!(
            Some(id()),
            fingerprint(&dir, hardware::TxCapabilities::default())
        );
        fs::remove_dir_all(dir)
    }
}
