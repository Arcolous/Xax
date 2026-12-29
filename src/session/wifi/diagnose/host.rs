// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Device-scoped kernel and power evidence. Do not persist free-form text,
//! identifiers, kernel timestamps or messages from other devices.
use super::*;
use nix::{libc, sys::time::TimeValLike, time::ClockId};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    sync::mpsc,
    thread,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::session::wifi) enum Event {
    Watching,
    SinceProbe {
        mcu_responses: u32,
        timeouts: u32,
        firmware_errors: u32,
        resets: u32,
    },
    Unavailable,
    Overrun,
    Limited,
    Power {
        autosuspend: Option<bool>,
        suspended: Option<bool>,
    },
    McuResponse,
    McuTimeout,
    FirmwareError,
    Timeout,
    Reset,
    Disconnect,
    Suspend,
    Resume,
    DriverError,
}

impl Event {
    pub fn show(self, at_us: u64) {
        match self {
            Self::Watching => (),
            Self::SinceProbe {
                mcu_responses,
                timeouts,
                firmware_errors,
                resets,
            } => println!(
                "  Since USB probe  |  {mcu_responses} MCU response errors, {timeouts} timeouts, {firmware_errors} firmware errors, {resets} resets."
            ),
            Self::Unavailable => {
                println!("  Kernel messages unavailable. Continuing with other diagnostics.")
            }
            _ => println!("  +{at_us} µs  Target  {self:?}"),
        }
    }
}

struct Target {
    power: PathBuf,
    prefixes: Vec<String>,
}

impl Target {
    fn new(port: &str) -> Self {
        let mut prefixes = Vec::new();
        let power = if let Some(name) = port.strip_prefix("wifi:") {
            prefixes.push(format!("{name}: "));
            let path = Path::new("/sys/class/net").join(name).join("device");
            if let (Ok(device), Ok(driver)) =
                (path.canonicalize(), path.join("driver").canonicalize())
                && let (Some(dev), Some(drv)) = (device.file_name(), driver.file_name())
            {
                prefixes.push(format!(
                    "{} {}: ",
                    drv.to_string_lossy(),
                    dev.to_string_lossy()
                ));
            }
            path
        } else {
            prefixes.push(format!("usb {port}: "));
            prefixes.push(format!("mt76x2u {port}:1.0: "));
            Path::new("/sys/bus/usb/devices").join(port)
        };
        Self {
            power: power.join("power"),
            prefixes,
        }
    }
    fn state(&self) -> Event {
        let read =
            |name: &str, yes: &str, no: &str| match std::fs::read_to_string(self.power.join(name))
                .ok()?
                .trim()
            {
                s if s == yes => Some(true),
                s if s == no => Some(false),
                _ => None,
            };
        Event::Power {
            autosuspend: read("control", "auto", "on"),
            suspended: read("runtime_status", "suspended", "active"),
        }
    }

    fn message<'a>(&self, line: &'a str) -> Option<(u64, &'a str)> {
        let (header, msg) = line.lines().next()?.split_once(';')?;
        let mut fields = header.split(',');
        if fields.next()?.parse::<u32>().ok()? > 7 {
            return None;
        }
        let us = fields.nth(1)?.parse().ok()?;
        let msg = self.prefixes.iter().find_map(|p| msg.strip_prefix(p))?;
        Some((us, msg))
    }

    fn parse(&self, line: &str) -> Option<(u64, Event)> {
        let (us, msg) = self.message(line)?;
        let msg = msg.to_ascii_lowercase();
        let timeout = msg.contains("timed out") || msg.contains("timeout") || msg.contains("-110");
        let error = msg.contains("error") || msg.contains("failed") || msg.contains("failure");
        use self::Event::*;
        let event = if msg.contains("mcu") && timeout {
            McuTimeout
        } else if msg.contains("mcu resp") {
            McuResponse
        } else if msg.contains("firmware") && (error || timeout) {
            FirmwareError
        } else if msg.contains("reset") {
            Reset
        } else if msg.contains("usb disconnect") {
            Disconnect
        } else if timeout {
            Timeout
        } else if error {
            DriverError
        } else if msg.contains("suspend") {
            Suspend
        } else if msg.contains("resume") {
            Resume
        } else {
            return None;
        };
        Some((us, event))
    }
}

// A probe can precede diagnosis. Count earlier events only when the
// current USB enumeration is still in the kernel ring. Never carry
// evidence across an unplug, a reused port or an incomplete read.
#[derive(Default)]
struct Probe {
    matched: bool,
    responses: u32,
    timeouts: u32,
    firmware: u32,
    resets: u32,
}
impl Probe {
    fn observe(&mut self, scope: &Target, devnum: u8, line: &str) {
        let Some((_, msg)) = scope.message(line) else {
            return;
        };
        if msg.starts_with("new ")
            && let Some((_, number)) = msg.split_once(" USB device number ")
        {
            *self = Self {
                matched: number
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u8>().ok())
                    == Some(devnum),
                ..Self::default()
            };
            return;
        }
        if self.matched
            && let Some((_, event)) = scope.parse(line)
        {
            match event {
                Event::Disconnect => *self = Self::default(),
                Event::McuResponse => self.responses += 1,
                Event::McuTimeout | Event::Timeout => self.timeouts += 1,
                Event::FirmwareError => self.firmware += 1,
                Event::Reset => self.resets += 1,
                _ => (),
            }
        }
    }

    fn summary(&self) -> Option<Event> {
        self.matched.then_some(Event::SinceProbe {
            mcu_responses: self.responses,
            timeouts: self.timeouts,
            firmware_errors: self.firmware,
            resets: self.resets,
        })
    }
}

fn history(scope: &Target, buffer: &mut [u8]) -> Option<Event> {
    let device = scope.power.parent()?;
    let devnum = std::fs::read_to_string(device.join("devnum"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/kmsg")
        .ok()?;
    let mut probe = Probe::default();
    // This descriptor is separate from the live watch. If there is too
    // much history, decline the summary instead of reporting a partial one.
    let until = Instant::now() + Duration::from_millis(75);
    for _ in 0..8192 {
        if Instant::now() > until {
            return None;
        }
        match file.read(buffer) {
            Ok(0) => return None,
            Ok(n) => {
                if let Ok(line) = std::str::from_utf8(&buffer[..n]) {
                    probe.observe(scope, devnum, line)
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return probe.summary(),
            Err(_) => return None,
        }
    }
    None
}

fn kernel() -> io::Result<File> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/kmsg")?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

// Never read sysfs or drain kmsg in the controller event loop. Bound both
// work per sample and records per report, even during a driver error flood.
pub(super) struct Watch {
    stop: Option<mpsc::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
    pub events: mpsc::Receiver<(u64, Event)>,
}
impl Watch {
    pub fn start(port: &str, start: Instant) -> io::Result<Self> {
        let target = Target::new(port);
        let mut file = kernel().ok();
        let receiver = !port.starts_with("wifi:");
        let origin = ClockId::CLOCK_MONOTONIC.now().ok().map(|t| {
            (t.num_microseconds() as u64).saturating_sub(start.elapsed().as_micros() as u64)
        });
        let (tx, events) = mpsc::sync_channel(258);
        let (stop, rx) = mpsc::channel();
        let worker = thread::Builder::new().spawn(move || {
            let now = || start.elapsed().as_micros() as u64;
            let _ = tx.try_send((
                now(),
                if file.is_some() {
                    Event::Watching
                } else {
                    Event::Unavailable
                },
            ));
            let mut state = None;
            let mut remaining = 256;
            let mut buffer = [0u8; 8192];
            if receiver
                && file.is_some()
                && let Some(probe) = history(&target, &mut buffer)
            {
                let _ = tx.try_send((now(), probe));
                remaining -= 1;
            }
            let mut done = false;
            loop {
                let new = target.state();
                if state != Some(new) && remaining > 0 {
                    let _ = tx.try_send((now(), new));
                    state = Some(new);
                    remaining -= 1;
                }
                for _ in 0..128 {
                    if remaining == 0 {
                        break;
                    }
                    let Some(f) = &mut file else { break };
                    let (us, event) = match f.read(&mut buffer) {
                        Ok(0) => {
                            file = None;
                            (now(), Event::Unavailable)
                        }
                        Ok(n) => {
                            let Some((stamp, event)) = std::str::from_utf8(&buffer[..n])
                                .ok()
                                .and_then(|s| target.parse(s))
                            else {
                                continue;
                            };
                            let at = now();
                            (
                                origin
                                    .and_then(|t| stamp.checked_sub(t))
                                    .filter(|t| *t <= at)
                                    .unwrap_or(at),
                                event,
                            )
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.raw_os_error() == Some(libc::EPIPE) => (now(), Event::Overrun),
                        Err(_) => {
                            file = None;
                            (now(), Event::Unavailable)
                        }
                    };
                    let _ = tx.try_send((us, event));
                    remaining -= 1;
                }
                if remaining == 0 {
                    let _ = tx.try_send((now(), Event::Limited));
                    break;
                }
                if done {
                    break;
                }
                done = !matches!(
                    rx.recv_timeout(Duration::from_millis(500)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                );
            }
        })?;
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
            events,
        })
    }
    pub fn stop(&mut self) {
        drop(self.stop.take());
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        self.stop()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn probe_counters_cannot_follow_another_device_or_an_earlier_connection() {
        let scope = Target::new("1-2");
        let mut p = Probe::default();
        let error = "3,2,10,-;mt76x2u 1-2:1.0: error: MCU resp evt:9 seq:1-0";
        p.observe(&scope, 7, error);
        assert!(p.summary().is_none());
        p.observe(
            &scope,
            7,
            "6,3,20,-;usb 1-2: new high-speed USB device number 7 using xhci_hcd",
        );
        for _ in 0..3 {
            p.observe(&scope, 7, error)
        }
        p.observe(&scope, 7, "3,3,21,-;mt76x2u 1-20:1.0: error: MCU resp");
        assert!(matches!(
            p.summary(),
            Some(Event::SinceProbe {
                mcu_responses: 3,
                ..
            })
        ));
        p.observe(
            &scope,
            7,
            "6,4,30,-;usb 1-2: USB disconnect, device number 7",
        );
        assert!(p.summary().is_none());
        p.observe(
            &scope,
            7,
            "6,5,40,-;usb 1-2: new high-speed USB device number 71 using xhci_hcd",
        );
        p.observe(&scope, 7, error);
        assert!(p.summary().is_none());
    }

    #[test]
    fn exact_target_and_typed_events_only() {
        let scope = Target::new("1-2");
        for msg in [
            "usb 1-20: reset",
            "mt76x2u 2-2:1.0: error",
            "usb 1-2: normal\n usb 1-2: reset",
            "device: usb 1-2: reset",
        ] {
            assert_eq!(scope.parse(&format!("3,4,99,-;{msg}")), None);
        }
        assert_eq!(scope.parse("11,0,99,-;usb 1-2: reset"), None);
        let item =
            scope.parse("3,1,100,-;mt76x2u 1-2:1.0: error: MCU resp evt:9 seq:1-0 private_address");
        assert_eq!(item, Some((100, Event::McuResponse)));
        assert_eq!(
            serde_json::to_string(&item).unwrap(),
            r#"[100,"mcu_response"]"#
        );
        assert_eq!(
            scope.parse("6,1,101,-;usb 1-2: reset high-speed USB device number 12"),
            Some((101, Event::Reset))
        );
    }
}
