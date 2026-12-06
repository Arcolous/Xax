use std::{
    fs::{self, File},
    io,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub const SLEEP: &str = "/run/xax-sleep";
pub const POLL: Duration = Duration::from_millis(100);

pub fn active_lock(device: &Path, marker: &Path, stop: &AtomicBool) -> io::Result<Option<File>> {
    while !stop.load(Ordering::Relaxed) {
        if !marker.try_exists()? {
            let file = File::open(device)?;
            match file.try_lock_shared() {
                // The sleep unit may have started between the check and the lock.
                Ok(()) if !marker.try_exists()? => return Ok(Some(file)),
                Ok(()) | Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(e)) => return Err(e),
            }
        }
        thread::sleep(POLL);
    }
    Ok(None)
}

pub fn wait_for_adapters() -> io::Result<()> {
    if !Path::new(SLEEP).is_dir() {
        return Err(io::Error::other(
            "sleep preparation requires the systemd sleep unit",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    for adapter in crate::usb::adapters()? {
        match File::open(adapter.sysfs()) {
            Ok(dir) => loop {
                match dir.try_lock() {
                    Ok(()) => break,
                    Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                        thread::sleep(POLL);
                    }
                    Err(e) => {
                        return Err(io::Error::other(format!(
                            "adapter {} did not finish sleep preparation: {e}",
                            adapter.port
                        )));
                    }
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn wake_enabled(device: &Path) -> io::Result<bool> {
    match fs::read_to_string(device.join("power/wakeup")) {
        Ok(policy) => Ok(policy.trim() == "enabled"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Release the barrier only after the firmware is prepared. The caller keeps
/// the USB claim until resume so a displaced driver cannot reset the radio.
pub fn await_resume(
    radio: &crate::radio::Radio,
    active: File,
    device: &Path,
    marker: &Path,
    stop: &AtomicBool,
) -> io::Result<bool> {
    let wake = wake_enabled(device).unwrap_or_else(|e| {
        eprintln!("Cannot read USB wake policy on {}: {e}", device.display());
        false
    });
    match radio.suspend(wake) {
        Ok(()) => println!(
            "Adapter {} ready for suspend (wireless wake {})",
            device.display(),
            if wake { "armed" } else { "disabled" }
        ),
        Err(e) => {
            eprintln!(
                "Wireless suspend on {} failed: {e}. Powering down the radio.",
                device.display()
            );
            radio.shutdown()?;
        }
    }
    drop(active);
    while marker.try_exists()? {
        if stop.load(Ordering::Relaxed) {
            radio.shutdown()?;
            return Ok(false);
        }
        thread::sleep(POLL);
    }
    Ok(!stop.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_barrier_and_wake_policy() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-pm-{}", std::process::id()));
        fs::create_dir(&root)?;
        let marker = root.join("sleep");
        let stop = AtomicBool::new(false);
        assert!(!wake_enabled(&root)?);
        fs::create_dir(root.join("power"))?;
        for (value, expected) in [("enabled\n", true), ("disabled\n", false), ("\n", false)] {
            fs::write(root.join("power/wakeup"), value)?;
            assert_eq!(wake_enabled(&root)?, expected);
        }

        let active = active_lock(&root, &marker, &stop)?.unwrap();
        fs::create_dir(&marker)?;
        let barrier = File::open(&root)?;
        assert!(matches!(
            barrier.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(active);
        barrier.try_lock().unwrap();
        drop(barrier);

        let (tx, rx) = std::sync::mpsc::channel();
        thread::scope(|scope| -> io::Result<()> {
            scope.spawn(|| tx.send(active_lock(&root, &marker, &stop)).unwrap());
            assert!(matches!(
                rx.recv_timeout(POLL * 2),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            fs::remove_dir(&marker)?;
            let resumed = rx.recv_timeout(Duration::from_secs(2)).unwrap()?;
            assert!(resumed.is_some());
            Ok(())
        })?;
        fs::remove_dir_all(root)
    }
}
