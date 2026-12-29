// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Temporary, per-wiphy WoWLAN configuration. The driver's AP suspend
//! behavior determines which management frames can wake the host.
use super::{Attributes, Nl80211, WIPHY, WOWLAN_TRIGGERS_SUPPORTED, attributes, get, hardware};
use crate::power;
use std::{
    fmt,
    fs::{self, File},
    io,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
};

// linux/nl80211.h
const GET_WOWLAN: u8 = 73;
const SET_WOWLAN: u8 = 74;
const WOWLAN_TRIGGERS: u16 = 117;
const DISCONNECT: u16 = 2;
const MAGIC_PKT: u16 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::session::wifi) enum Trigger {
    Magic,
    Disconnect,
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Magic => "magic packet",
            Self::Disconnect => "disconnect",
        })
    }
}

impl Trigger {
    fn kind(self) -> u16 {
        match self {
            Self::Magic => MAGIC_PKT,
            Self::Disconnect => DISCONNECT,
        }
    }
}

// Neither trigger matches a controller association. Request the narrower
// option first and never opt into all traffic or raw packet patterns.
pub(in crate::session::wifi) fn trigger(phy_data: &[u8]) -> Option<Trigger> {
    let supported = get(phy_data, WOWLAN_TRIGGERS_SUPPORTED)?;
    [Trigger::Magic, Trigger::Disconnect]
        .into_iter()
        .find(|t| get(supported, t.kind()) == Some(&[]))
}

fn radio(phy: u32) -> PathBuf {
    PathBuf::from(format!("/sys/class/ieee80211/phy{phy}"))
}

pub(in crate::session::wifi) fn wake_device(phy: u32) -> io::Result<PathBuf> {
    endpoint(&radio(phy).join("device").canonicalize()?)
}

// A USB interface delegates remote wake to its own USB device. Never
// walk up the device tree looking for a wake-capable hub or PCI bridge.
fn endpoint(device: &Path) -> io::Result<PathBuf> {
    if power::wake_policy(device)?.is_some() {
        return Ok(device.to_owned());
    }
    if fs::read_to_string(device.join("uevent"))?
        .lines()
        .any(|line| line == "DEVTYPE=usb_interface")
        && let Some(parent) = device.parent()
        && fs::read_to_string(parent.join("uevent"))?
            .lines()
            .any(|line| line == "DEVTYPE=usb_device")
        && fs::read_to_string(parent.join("bDeviceClass"))?.trim() != "09"
        && power::wake_policy(parent)?.is_some()
    {
        return Ok(parent.to_owned());
    }
    Err(io::Error::other(
        "no readable hardware wake policy for this radio",
    ))
}

fn target(phy: u32) -> Attributes {
    let mut attrs = Attributes::default();
    attrs.number(WIPHY, phy);
    attrs
}

// Linux returns no attributes when disabled. Treat any other answer,
// even an identical trigger on entry, as somebody else's policy.
pub(in crate::session::wifi) fn idle(nl: &Nl80211, phy: u32) -> io::Result<bool> {
    Ok(nl.query(GET_WOWLAN, &target(phy))?.is_empty())
}

pub(super) fn configured(reply: &[u8], flags: &Attributes) -> io::Result<bool> {
    if reply.is_empty() {
        return Ok(false);
    }
    let mut expected = Attributes::default();
    expected.put(WOWLAN_TRIGGERS, flags.bytes());
    if reply != expected.bytes() {
        return Err(io::Error::other(
            "unexpected WoWLAN policy, leaving it untouched",
        ));
    }
    Ok(true)
}

pub(in crate::session::wifi) fn with_trigger<T>(
    nl: &Nl80211,
    phy: u32,
    trigger: Trigger,
    trial: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let mut flags = Attributes::default();
    flags.put(trigger.kind(), &[]);
    with_flags(nl, phy, &flags, None, trial)
}

pub(super) fn with_flags<T>(
    nl: &Nl80211,
    phy: u32,
    flags: &Attributes,
    // The MT7922 experiment requires initially disabled hardware wake
    // and tests the driver's automatic transition without manual writes.
    lab: Option<fn(&Path) -> io::Result<()>>,
    trial: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let path = radio(phy);
    let original = File::open(&path)?;
    let same_radio = || {
        let current = fs::metadata(&path)?;
        let saved = original.metadata()?;
        if (current.dev(), current.ino()) != (saved.dev(), saved.ino())
            || fs::read_to_string(path.join("index"))?.trim() != phy.to_string()
        {
            return Err(io::Error::other("Wi-Fi radio changed during WoWLAN setup"));
        }
        Ok(())
    };
    let device = wake_device(phy)?;
    if let Some(check) = lab {
        check(&device)?;
    }
    // Hold the original sysfs attribute across suspend. A replacement
    // card in the same slot must never receive a policy write.
    let wake = File::options()
        .read(true)
        .write(lab.is_none())
        .open(device.join("power/wakeup"))?;
    let caps = hardware(nl, phy)?;
    let supported = get(&caps, WOWLAN_TRIGGERS_SUPPORTED).unwrap_or_default();
    if flags.bytes().is_empty()
        || !attributes(flags.bytes()).all(|(kind, data)| {
            get(supported, kind).is_some_and(|v| v.is_empty() == data.is_empty())
        })
    {
        return Err(io::Error::other(
            "radio does not advertise the requested WoWLAN trigger",
        ));
    }
    let disable = target(phy);
    let mut enable = target(phy);
    enable.put(WOWLAN_TRIGGERS, flags.bytes());
    let read = || {
        same_radio()?;
        let data = nl.query(GET_WOWLAN, &disable)?;
        configured(&data, flags)
    };
    let set = |on| {
        same_radio()?;
        nl.apply(SET_WOWLAN, if on { &enable } else { &disable })
    };
    Policy::run(&read, &set, &wake, lab.is_none(), trial)
}

fn enabled(wake: &File) -> io::Result<bool> {
    let mut buf = [0; 32];
    let n = wake.read_at(&mut buf, 0)?;
    match buf[..n].trim_ascii() {
        b"enabled" => Ok(true),
        b"disabled" => Ok(false),
        _ => Err(io::Error::other("unknown hardware wake policy")),
    }
}

fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    )
}

struct Policy<'a> {
    read: &'a dyn Fn() -> io::Result<bool>,
    set: &'a dyn Fn(bool) -> io::Result<()>,
    wake: &'a File,
    original: bool,
    manage: bool,
    pending: bool,
}

impl Policy<'_> {
    fn run<T>(
        read: &dyn Fn() -> io::Result<bool>,
        set: &dyn Fn(bool) -> io::Result<()>,
        wake: &File,
        manage: bool,
        trial: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let original = enabled(wake)?;
        if (!manage && original) || read()? {
            return Err(io::Error::other(
                "wake policy already configured, leaving it untouched",
            ));
        }
        // A lost ACK can still mean the write succeeded.
        let mut policy = Policy {
            read,
            set,
            wake,
            original,
            manage,
            pending: true,
        };
        let result = set(true).and_then(|()| {
            if manage && !original && !enabled(wake)? && read()? {
                wake.write_all_at(b"enabled\n", 0)?;
            }
            if !read()? || !enabled(wake)? {
                return Err(io::Error::other("WoWLAN or hardware wake did not enable"));
            }
            trial()
        });
        let restored = policy.restore().map_err(|e| {
            io::Error::other(format!(
                "cannot verify WoWLAN and hardware wake restoration: {e}"
            ))
        })?;
        if !restored && result.is_ok() {
            return Err(io::Error::other("wake settings changed while suspended"));
        }
        result
    }

    fn restore(&mut self) -> io::Result<bool> {
        self.pending = false;
        let read = || match (self.read)() {
            Err(e) if transient(&e) => (self.read)(),
            result => result,
        };
        if !read()? {
            return Ok(false);
        }
        // Remove only the exact configuration we wrote. Clearing it may
        // itself disable hardware wake, even if already enabled on entry.
        let active = enabled(self.wake);
        for attempt in 0..2 {
            let ack = (self.set)(false);
            if !read()? {
                break;
            }
            // Retry a lost write only after another exact readback.
            if attempt == 0 && ack.as_ref().is_err_and(transient) {
                continue;
            }
            ack?;
            return Err(io::Error::other("WoWLAN did not disable"));
        }
        if !active? {
            return Ok(false);
        }
        if enabled(self.wake)? != self.original {
            if !self.manage {
                return Err(io::Error::other("driver did not restore hardware wake"));
            }
            let bytes: &[u8] = if self.original {
                b"enabled\n"
            } else {
                b"disabled\n"
            };
            self.wake.write_all_at(bytes, 0)?;
            if enabled(self.wake)? != self.original {
                return Err(io::Error::other("hardware wake policy did not restore"));
            }
        }
        Ok(true)
    }
}

impl Drop for Policy<'_> {
    fn drop(&mut self) {
        if self.pending
            && let Err(e) = self.restore()
        {
            eprintln!("Cannot restore WoWLAN: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::memfd::{MFdFlags, memfd_create};
    use std::cell::Cell;

    #[test]
    fn only_advertised_flag_triggers_can_enter_wowlan() {
        let mut supported = Attributes::default();
        let choose = |caps: &Attributes| {
            let mut phy = Attributes::default();
            phy.put(WOWLAN_TRIGGERS_SUPPORTED, caps.bytes());
            trigger(phy.bytes())
        };
        assert_eq!(trigger(&[]), None);
        assert_eq!(choose(&supported), None);
        supported.put(1, &[]); // any
        supported.put(4, &[0; 16]); // patterns
        supported.put(18, &[1; 4]); // network detect
        assert_eq!(choose(&supported), None);
        supported.put(DISCONNECT, &[]);
        assert_eq!(choose(&supported), Some(Trigger::Disconnect));
        supported.put(MAGIC_PKT, &[]);
        assert_eq!(choose(&supported), Some(Trigger::Magic));
        let mut malformed = Attributes::default();
        malformed.put(MAGIC_PKT, &[0]);
        assert_eq!(choose(&malformed), None);
    }

    #[test]
    fn only_our_exact_trigger_can_be_removed() {
        for (kind, extra) in [(MAGIC_PKT, DISCONNECT), (DISCONNECT, MAGIC_PKT)] {
            let mut flags = Attributes::default();
            flags.put(kind, &[]);
            assert!(!configured(&[], &flags).unwrap());
            let mut reply = Attributes::default();
            reply.put(WOWLAN_TRIGGERS, flags.bytes());
            assert!(configured(reply.bytes(), &flags).unwrap());
            for len in 1..reply.bytes().len() {
                assert!(configured(&reply.bytes()[..len], &flags).is_err());
            }
            reply.number(WIPHY, 3);
            assert!(configured(reply.bytes(), &flags).is_err());
            let mut combined = Attributes::default();
            combined.put(kind, &[]);
            combined.put(extra, &[]);
            let mut other = Attributes::default();
            other.put(WOWLAN_TRIGGERS, combined.bytes());
            assert!(configured(other.bytes(), &flags).is_err());
        }
    }

    #[test]
    fn pci_and_usb_never_borrow_wake_from_a_bridge_or_hub() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-wow-{}", std::process::id()));
        let device = root.join("child");
        fs::create_dir(&root)?;
        fs::create_dir(&device)?;
        fs::create_dir(root.join("power"))?;
        fs::write(root.join("power/wakeup"), "disabled\n")?;
        fs::write(device.join("uevent"), "DRIVER=ath12k_pci\n")?;
        assert!(endpoint(&device).is_err());
        fs::create_dir(device.join("power"))?;
        fs::write(device.join("power/wakeup"), "enabled\n")?;
        assert_eq!(endpoint(&device)?, device);
        fs::write(device.join("power/wakeup"), "\n")?;
        fs::write(device.join("uevent"), "DEVTYPE=usb_interface\n")?;
        fs::write(root.join("uevent"), "DEVTYPE=usb_device\n")?;
        fs::write(root.join("bDeviceClass"), "09\n")?;
        assert!(endpoint(&device).is_err());
        fs::write(root.join("bDeviceClass"), "00\n")?;
        assert_eq!(endpoint(&device)?, root);
        fs::remove_dir_all(root)
    }

    fn policy_file(original: bool) -> io::Result<File> {
        let wake = File::from(memfd_create("xax-wow", MFdFlags::MFD_CLOEXEC)?);
        wake.write_all_at(
            if original {
                b"enabled\n"
            } else {
                b"disabled\n"
            },
            0,
        )?;
        Ok(wake)
    }

    // Exercise the real lock, marker, policy guard and evidence collection
    // together. Only the netlink response and the kernel files are simulated.
    #[test]
    fn suspend_barrier_sees_the_armed_policy_and_cleanup_survives_cancellation() -> io::Result<()> {
        use super::super::{evidence::Before, suspend};
        use std::{
            sync::atomic::{AtomicBool, Ordering},
            thread,
            time::{Duration, Instant},
        };
        let sys = std::env::temp_dir().join(format!("xax-wifi-cycle-{}", std::process::id()));
        let marker = sys.join("sleep");
        let device = sys.join("devices/card");
        let power = sys.join("power");
        let events = device.join("power/wakeup_count");
        let success = power.join("suspend_stats/success");
        fs::create_dir(&sys)?;
        fs::create_dir_all(device.join("power"))?;
        fs::create_dir_all(power.join("suspend_stats"))?;
        fs::write(power.join("suspend_stats/fail"), "0")?;
        fs::write(device.join("irq"), "9")?;
        let wake = policy_file(false)?;
        let armed = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        let read = || Ok(armed.load(Ordering::SeqCst));
        let set = |on| {
            assert_ne!(armed.swap(on, Ordering::SeqCst), on);
            Ok(())
        };
        // Reuse one endpoint, including after an aborted transition.
        for resumed in [true, false, true] {
            let mut active = power::try_active_lock(&sys, &marker)?;
            assert!(active.is_some());
            fs::write(&success, "10")?;
            fs::write(&events, "0")?;
            fs::create_dir(&marker)?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let report = thread::scope(|scope| {
                scope.spawn(|| {
                    let barrier = File::open(&sys).unwrap();
                    while barrier.try_lock().is_err() {
                        assert!(Instant::now() < deadline);
                        thread::yield_now();
                    }
                    assert!(read().unwrap() && enabled(&wake).unwrap());
                    if resumed {
                        fs::write(&success, "11").unwrap();
                        fs::write(power.join("pm_wakeup_irq"), "9").unwrap();
                        fs::write(&events, "1").unwrap();
                    }
                    fs::remove_dir(&marker).unwrap();
                });
                Policy::run(&read, &set, &wake, true, || {
                    let before = Before::read(&sys, device.clone())?;
                    suspend::wait(&mut active, &marker, &stop, false, deadline)?;
                    before.check(&power)
                })
            });
            assert_eq!(report.is_ok(), resumed);
            if let Ok(report) = report {
                let details = report.to_string();
                assert!(details.contains("events 0 -> 1") && details.contains("matches a Wi-Fi"));
            }
            assert!(!read()? && !enabled(&wake)?);
        }
        fs::remove_dir_all(sys)
    }

    #[test]
    fn verify_restore_on_success_and_failure() -> io::Result<()> {
        for original in [false, true] {
            for automatic in [false, true] {
                for (lost_ack, interrupted) in [
                    (None, false),
                    (Some(true), false),
                    (Some(false), false),
                    (None, true),
                ] {
                    let wake = policy_file(original)?;
                    let armed = Cell::new(false);
                    let set = |on| {
                        assert_ne!(armed.replace(on), on);
                        if automatic {
                            wake.write_all_at(if on { b"enabled\n" } else { b"disabled\n" }, 0)?;
                        }
                        if lost_ack == Some(on) {
                            return Err(io::ErrorKind::TimedOut.into());
                        }
                        Ok(())
                    };
                    let result = Policy::run(&|| Ok(armed.get()), &set, &wake, true, || {
                        assert_ne!(lost_ack, Some(true));
                        assert!(armed.get() && enabled(&wake)?);
                        if interrupted {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        Ok(())
                    });
                    assert_eq!(result.is_err(), interrupted || lost_ack == Some(true));
                    assert!(!armed.get());
                    assert_eq!(enabled(&wake)?, original);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn no_overwrite_on_busy_replaced_or_disarmed_policy() -> io::Result<()> {
        let wake = policy_file(false)?;
        let never = || -> io::Result<()> { panic!("trial ran without a verified wake policy") };
        assert!(Policy::run(&|| Ok(true), &|_| panic!(), &wake, true, never).is_err());
        for replacement in [Some(false), None] {
            let armed = Cell::new(Some(false));
            let read = || {
                armed
                    .get()
                    .ok_or_else(|| io::Error::other("different policy"))
            };
            let set = |on: bool| {
                assert!(on, "attempted to clear a different policy");
                armed.set(Some(true));
                Ok(())
            };
            let result = Policy::run(&read, &set, &wake, true, || {
                armed.set(replacement);
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(armed.get(), replacement);
            assert!(enabled(&wake)?);
        }
        Ok(())
    }

    #[test]
    fn failure_to_arm_and_interrupted_cleanup_still_disarm() -> io::Result<()> {
        let wake = policy_file(false)?;
        let armed = Cell::new(false);
        let interrupted = Cell::new(false);
        let missed_write = Cell::new(false);
        let read = || {
            if interrupted.replace(false) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Ok(armed.get())
        };
        let set = |on: bool| {
            if missed_write.replace(false) {
                assert!(!on);
                return Err(io::ErrorKind::Interrupted.into());
            }
            assert_ne!(armed.replace(on), on);
            Ok(())
        };
        // The lab requires the driver to toggle wake itself.
        assert!(
            Policy::run(&read, &set, &wake, false, || -> io::Result<()> {
                panic!("hardware wake is disabled")
            })
            .is_err()
        );
        assert!(!armed.get() && !enabled(&wake)?);
        Policy::run(&read, &set, &wake, true, || {
            interrupted.set(true);
            missed_write.set(true);
            Ok(())
        })?;
        assert!(!armed.get() && !enabled(&wake)?);
        Ok(())
    }
}
