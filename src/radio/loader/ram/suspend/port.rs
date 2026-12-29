// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Awake host tests of a single USB port.
use super::*;
use std::io::Read;

pub(in crate::radio) fn preflight(device: &Path) -> io::Result<()> {
    // Only the measured, bus-powered original configuration. Don't change
    // the autosuspend delay to fit the host's seven-second observation limit.
    let delay = fs::read_to_string(device.join("power/autosuspend_delay_ms"))?;
    if self_powered(device)? || !matches!(delay.trim().parse::<u32>(), Ok(0..=5000)) {
        return Err(io::Error::other(
            "expected a bus-powered receiver with a 0–5000 ms autosuspend delay",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Trigger<'a> {
    Host,
    Button,
    Controller(&'a AtomicBool),
}

fn wait_for(runtime: &File, wanted: &[u8], seconds: u64, trigger: Trigger<'_>) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut buf = [0; 32];
    loop {
        if matches!(trigger, Trigger::Controller(stop) if stop.load(Ordering::Relaxed)) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Path::new(power::SLEEP).try_exists()? {
            return Err(io::Error::other("system sleep preparation started"));
        }
        let n = runtime.read_at(&mut buf, 0)?;
        if buf[..n].trim_ascii() == wanted {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "timed out waiting for USB {}, last state {}",
                String::from_utf8_lossy(wanted),
                String::from_utf8_lossy(buf[..n].trim_ascii())
            )));
        }
        sleep(Duration::from_millis(20));
    }
}

// Do not issue any USB requests between allowing autosuspend and observing
// runtime_status. Cleanup can wake the port, so retain the observation.
fn cycle(usb: &Usb, runtime: &File, trigger: Trigger<'_>) -> io::Result<()> {
    usb.allow_suspend(true)?;
    let observed = wait_for(runtime, b"suspended", 7, trigger).and_then(|()| match trigger {
        Trigger::Controller(_) => {
            println!(
                "USB suspended. Turn on one saved controller now. It will flash without connecting."
            );
            wait_for(runtime, b"active", 15, trigger)
        }
        Trigger::Button => {
            println!("USB suspended. Press and release the dongle button once now.");
            wait_for(runtime, b"active", 12, trigger)
        }
        Trigger::Host => {
            sleep(Duration::from_millis(200));
            Ok(())
        }
    });
    usb.allow_suspend(false)?;
    observed
}

fn check(usb: &Usb, runtime: &File, base: u16, trigger: Trigger<'_>) -> io::Result<()> {
    if matches!(trigger, Trigger::Button) {
        println!("Checking USB suspend and host resume. Leave the button released.");
        cycle(usb, runtime, Trigger::Host)?;
        let passive = Report::read(Port(usb), 0x6249)?;
        println!("Host resume {passive:?}");
        passive.verify(1, 0)?;
        if passive.pressed || status(usb)? != base {
            return Err(io::Error::other("button held or USB status changed"));
        }
    }

    // SET_FEATURE(DEVICE_REMOTE_WAKEUP) on this device for one test cycle.
    let result = (|| {
        usb.control(0, 3, 1, 0, &mut [])?;
        if status(usb)? != base | 2 {
            return Err(io::Error::other("USB remote wake not authorized"));
        }
        let observed = cycle(usb, runtime, trigger);
        let report = Report::read(Port(usb), 0x3027)?;
        if matches!(trigger, Trigger::Controller(_)) {
            println!("Controller cycle {report:?}");
            rx::after_resume(Port(usb), false)?;
            observed?;
            return report.verify(1, 1);
        }
        println!("Button cycle {report:?}");
        observed?;
        report.verify(2, 1)
    })();
    clear_remote(usb, base)?;
    result
}

fn run(
    usb: &Usb,
    device: &Path,
    self_powered: bool,
    report: Report,
    trigger: Trigger<'_>,
) -> io::Result<()> {
    report.verify(0, 0)?;
    let dir = device.join("power");
    let runtime = File::open(dir.join("runtime_status"))?;
    let mut control = OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("control"))?;
    let mut previous = String::new();
    control.read_to_string(&mut previous)?;
    let base = u16::from(self_powered);
    // Verify the original open USB device still responds after opening all
    // sysfs files. A replug cannot redirect them to the replacement device.
    if status(usb)? != base || report.pressed || !matches!(previous.trim(), "auto" | "on") {
        return Err(io::Error::other(
            "unexpected initial USB status or held button",
        ));
    }
    if previous.trim() == "on" {
        control.write_all_at(b"auto", 0)?;
    }
    let result = check(usb, &runtime, base, trigger);
    if previous.trim() == "on" {
        control.write_all_at(b"on", 0)?;
    }
    result
}

pub(in crate::radio::loader::ram) fn test(
    usb: &Usb,
    device: &Path,
    self_powered: bool,
    report: Report,
) -> io::Result<()> {
    run(usb, device, self_powered, report, Trigger::Button)?;
    println!("Dongle button woke its USB port. The PC stayed awake.");
    Ok(())
}

pub(in crate::radio) fn controller(usb: &Usb, device: &Path, stop: &AtomicBool) -> io::Result<()> {
    let report = Report::read(Port(usb), 0x6249)?;
    if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
        return Err(io::ErrorKind::Interrupted.into());
    }
    println!("Waiting for the Xbox USB port to suspend. Leave controllers off until prompted.");
    run(usb, device, false, report, Trigger::Controller(stop))?;
    println!("A saved controller woke the dongle's USB port. The PC stayed awake.");
    Ok(())
}
