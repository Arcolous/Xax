// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Keep the usbfs claim across either a port test or a system sleep.
//! Only system sleep temporarily enables this device's wake policy.
use super::{AtomicBool, Ordering, Port, Report, Usb, power, rx};
use crate::usb::Transfers;
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::Path,
    thread::sleep,
    time::{Duration, Instant},
};

pub(super) fn self_powered(device: &Path) -> io::Result<bool> {
    let attributes = fs::read_to_string(device.join("bmAttributes"))?;
    let bits = u8::from_str_radix(attributes.trim().trim_start_matches("0x"), 16)
        .map_err(io::Error::other)?;
    if bits & 0x20 == 0 {
        return Err(io::Error::other(
            "USB configuration lacks remote wake support",
        ));
    }
    Ok(bits & 0x40 != 0)
}

#[cfg(xax_wake_ram)]
mod port;
#[cfg(xax_wake_ram)]
pub(super) use port::test;
#[cfg(xax_wake_ram)]
pub(in crate::radio) use port::{controller, preflight};

fn status(usb: &Usb) -> io::Result<u16> {
    let mut data = [0; 2];
    usb.control(0x80, 0, 0, 0, &mut data)?;
    Ok(u16::from_le_bytes(data))
}

fn clear_remote(usb: &Usb, base: u16) -> io::Result<()> {
    // Normally Linux clears the feature on resume. Also clear it if
    // the host did not consume the request, including on errors.
    usb.control(0, 1, 1, 0, &mut [])?;
    if status(usb)? != base {
        return Err(io::Error::other("USB wake permission did not clear"));
    }
    Ok(())
}

impl Report {
    fn verify(&self, cycle: u8, pulses: u8) -> io::Result<()> {
        // Self-initiated wake can complete without its own resume IRQ.
        // Require a new kernel GET_STATUS on every return, in addition to
        // observing the active port before any test-side USB request.
        let interrupts = self.resume_irqs == cycle
            || (pulses == 1 && self.resume_irqs.checked_add(1) == Some(cycle));
        if !(4..=8).contains(&self.pulse_ms)
            || !interrupts
            || (self.suspends, self.host_checks, self.pulses) != (cycle, cycle, pulses)
        {
            return Err(io::Error::other(
                "receiver timing or USB event counts did not match",
            ));
        }
        Ok(())
    }
}

fn suspends() -> io::Result<u32> {
    fs::read_to_string("/sys/power/suspend_stats/success")?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

// Hold the original sysfs file across the sleep. A replacement device
// on the same port must never receive a policy write.
pub(in crate::radio) struct SystemWake {
    policy: File,
    before: u32,
}

fn enabled(policy: &File) -> io::Result<bool> {
    let mut buf = [0; 32];
    let n = policy.read_at(&mut buf, 0)?;
    match buf[..n].trim_ascii() {
        b"enabled" => Ok(true),
        b"disabled" => Ok(false),
        _ => Err(io::Error::other("unknown USB wake policy")),
    }
}

fn with_wake(policy: &File, wait: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    if enabled(policy)? {
        return wait();
    }
    policy.write_all_at(b"enabled\n", 0)?;
    let result = enabled(policy).and_then(|on| {
        if !on {
            return Err(io::Error::other("failed to enable USB wake"));
        }
        wait()
    });
    policy.write_all_at(b"disabled\n", 0)?;
    if enabled(policy)? {
        return Err(io::Error::other("failed to restore USB wake policy"));
    }
    wake_trace!("Restored this receiver's USB wake setting to disabled.");
    result
}

impl SystemWake {
    pub(in crate::radio) fn open(device: &Path) -> io::Result<Self> {
        if self_powered(device)? || fs::read_to_string(device.join("power/control"))?.trim() != "on"
        {
            return Err(io::Error::other(
                "expected a bus-powered receiver with runtime suspend off",
            ));
        }
        let policy = OpenOptions::new()
            .read(true)
            .write(true)
            .open(device.join("power/wakeup"))?;
        enabled(&policy)?;
        Ok(Self {
            policy,
            before: suspends()?,
        })
    }

    pub(in crate::radio) fn run(
        self,
        usb: &Usb,
        active: &File,
        stop: &AtomicBool,
        continuous: bool,
    ) -> io::Result<()> {
        let bus = Port(usb);
        let observed = with_wake(&self.policy, || {
            let initial = Report::read(bus, 0x6249)?;
            initial.verify(0, 0)?;
            if initial.pressed || status(usb)? != 0 {
                return Err(io::Error::other(
                    "unexpected initial USB status or held button",
                ));
            }
            let marker = Path::new(power::SLEEP);
            if !marker.is_dir() || stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            // Only Linux can issue SET_FEATURE during this suspend. Do
            // not touch the port until systemd removes the sleep marker.
            if continuous {
                println!("Controller wake ready.");
            } else {
                wake_trace!("Ready for one system sleep. Turn on a saved controller once asleep.");
            }
            active.unlock()?;
            let deadline = Instant::now() + Duration::from_secs(90);
            while marker.try_exists()? {
                if Instant::now() >= deadline {
                    return Err(io::Error::other(
                        "sleep service did not release the receiver",
                    ));
                }
                sleep(power::POLL);
            }
            active.try_lock_shared().map_err(io::Error::other)?;
            let after = suspends()?;
            wake_trace!("Linux completed suspends {} -> {after}.", self.before);
            if after != self.before.wrapping_add(1) {
                return Err(io::Error::other("expected one completed Linux suspend"));
            }
            Ok(())
        });
        // Capture the firmware counters before our own GET_STATUS. Stop
        // even when preparation was canceled or the PC woke another way.
        let report = Report::read(bus, 0x3027);
        if let Ok(report) = &report {
            wake_trace!("System sleep {report:?}");
        }
        let matched = rx::after_resume(bus, continuous);
        clear_remote(usb, 0)?;
        observed?;
        let matched = matched?;
        report?.verify(1, u8::from(matched))?;
        if !matched {
            println!("Resumed without a controller wake request.");
            return Ok(());
        }
        println!("Sent a USB wake signal for a paired controller.");
        Ok(())
    }
}

#[test]
fn system_wake_restores_only_the_original_device_even_if_sleep_aborts() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("xax-wake-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let path = dir.join("wakeup");
    for initial in ["enabled\n", "disabled\n", "unknown\n"] {
        for abort in [true, false] {
            fs::write(&path, initial)?;
            let policy = OpenOptions::new().read(true).write(true).open(&path)?;
            let mut called = false;
            let result = with_wake(&policy, || {
                called = true;
                assert!(enabled(&policy)?);
                fs::remove_file(&path)?;
                fs::write(&path, "replacement")?;
                if abort {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            });
            assert_eq!(called, initial != "unknown\n");
            assert_eq!(result.is_ok(), called && !abort);
            if called {
                assert_eq!(enabled(&policy)?, initial == "enabled\n");
                assert_eq!(fs::read_to_string(&path)?, "replacement");
            } else {
                assert_eq!(fs::read_to_string(&path)?, initial);
            }
        }
    }
    fs::remove_dir_all(dir)
}

#[test]
fn one_controller_wake_needs_a_host_check_and_exactly_one_signal() {
    let mut report = Report {
        pressed: false,
        host_checks: 1,
        frame: 0,
        suspends: 1,
        resume_irqs: 0,
        pulses: 1,
        pulse_ms: 5,
    };
    for irqs in 0..=2 {
        report.resume_irqs = irqs;
        assert_eq!(report.verify(1, 1).is_ok(), irqs <= 1);
    }
    report.resume_irqs = 0;
    for (suspends, checks, pulses) in [(0, 0, 1), (2, 1, 1), (1, 0, 1), (1, 1, 0), (1, 1, 2)] {
        (report.suspends, report.host_checks, report.pulses) = (suspends, checks, pulses);
        assert!(report.verify(1, 1).is_err());
    }
}

#[test]
fn require_both_bus_transitions_and_exactly_one_button_pulse() {
    let mut report = Report {
        pressed: false,
        host_checks: 2,
        frame: 0,
        suspends: 2,
        resume_irqs: 2,
        pulses: 1,
        pulse_ms: 5,
    };
    assert!(report.verify(2, 1).is_ok());
    report.resume_irqs = 1;
    assert!(report.verify(2, 1).is_ok());
    report.host_checks = 1;
    assert!(report.verify(2, 1).is_err());
    report.host_checks = 2;
    for pulses in [0, 2] {
        report.pulses = pulses;
        assert!(report.verify(2, 1).is_err());
    }
    report.pulses = 1;
    report.pulse_ms = 0;
    assert!(report.verify(2, 1).is_err());
}
