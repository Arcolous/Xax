// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use std::{
    fs::{self, File},
    io,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub const SLEEP: &str = "/run/xax-sleep";
pub const POLL: Duration = Duration::from_millis(100);

/// One logind lock per adapter. The pipe keeps cat alive while input is
/// active, and also releases the lock if Xax exits without running Drop.
/// The helper handles the D-Bus round trip outside the radio thread.
#[derive(Default)]
pub struct Inhibitor {
    helper: Option<Child>,
    retry: Option<Instant>,
}

impl Inhibitor {
    fn command() -> Command {
        let mut command = Command::new("systemd-inhibit");
        command
            .args([
                // A sleep lock would also veto explicit suspend requests.
                "--what=idle",
                "--mode=block",
                "--who=Xax",
                "--why=Wireless controller in use",
                "--no-ask-password",
                "cat",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        command
    }

    pub fn update(&mut self, active: bool, now: Instant) {
        self.update_with(active, now, || Self::command().spawn());
    }

    fn update_with(
        &mut self,
        active: bool,
        now: Instant,
        start: impl FnOnce() -> io::Result<Child>,
    ) {
        if let Some(child) = &mut self.helper {
            if !active {
                // Signal EOF and reap on a later poll without blocking input.
                child.stdin.take();
            }
            match child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => {
                    if child.stdin.is_some() {
                        eprintln!("Idle inhibitor exited unexpectedly: {status}");
                        self.retry = Some(now + Duration::from_secs(30));
                    }
                    self.helper = None;
                }
                Err(e) => {
                    eprintln!("Cannot check idle inhibitor: {e}");
                    self.stop();
                    self.retry = Some(now + Duration::from_secs(30));
                }
            }
        }
        if active && self.retry.is_none_or(|deadline| now >= deadline) {
            match start() {
                Ok(child) => self.helper = Some(child),
                Err(e) => {
                    eprintln!("Cannot inhibit idle actions: {e}");
                    self.retry = Some(now + Duration::from_secs(30));
                }
            }
        }
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.helper.take() {
            child.stdin.take();
            // Don't stall shutdown or suspend waiting for a hung system bus.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn try_active_lock(device: &Path, marker: &Path) -> io::Result<Option<File>> {
    if marker.try_exists()? {
        return Ok(None);
    }
    let file = File::open(device)?;
    match file.try_lock_shared() {
        // The sleep unit may have started between the check and the lock.
        Ok(()) if !marker.try_exists()? => Ok(Some(file)),
        Ok(()) | Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

pub fn active_lock(device: &Path, marker: &Path, stop: &AtomicBool) -> io::Result<Option<File>> {
    while !stop.load(Ordering::Relaxed) {
        if let Some(file) = try_active_lock(device, marker)? {
            return Ok(Some(file));
        }
        thread::sleep(POLL);
    }
    Ok(None)
}

fn wait_for_release(path: &Path, name: &str, deadline: Instant) -> io::Result<()> {
    let dir = match File::open(path) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    loop {
        match dir.try_lock() {
            Ok(()) => return Ok(()),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => thread::sleep(POLL),
            Err(e) => {
                return Err(io::Error::other(format!(
                    "{name} did not finish sleep preparation: {e}"
                )));
            }
        }
    }
}

pub fn wait_for_adapters() -> io::Result<()> {
    if !Path::new(SLEEP).is_dir() {
        return Err(io::Error::other(
            "sleep preparation requires the systemd sleep unit",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    for adapter in crate::usb::adapters()? {
        wait_for_release(
            &adapter.sysfs(),
            &format!("adapter {}", adapter.port),
            deadline,
        )?;
    }
    // All computer cards share this private, stable directory. No need to
    // discover unrelated radios or depend on an interface surviving sleep.
    wait_for_release(&crate::bonds::Bonds::state_dir()?, "Xax Wi-Fi", deadline)
}

pub fn wake_policy(device: &Path) -> io::Result<Option<bool>> {
    match fs::read_to_string(device.join("power/wakeup")) {
        Ok(policy) => Ok(match policy.trim() {
            "enabled" => Some(true),
            "disabled" => Some(false),
            _ => None,
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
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
    let wake = wake_policy(device).unwrap_or_else(|e| {
        eprintln!("Cannot read USB wake policy on {}: {e}", device.display());
        None
    }) == Some(true);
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
    fn controller_activity_only_inhibits_idle() {
        let command = Inhibitor::command();
        let targets: Vec<_> = command
            .get_args()
            .filter_map(|arg| arg.to_str()?.strip_prefix("--what="))
            .collect();
        assert_eq!(targets, ["idle"]);
    }

    #[test]
    fn inhibitor_follows_activity_and_reaps_helper() {
        let now = Instant::now();
        let mut lock = Inhibitor::default();
        let unexpected = || panic!("unexpected inhibitor acquisition");
        lock.update_with(false, now, unexpected);
        lock.update_with(true, now, || {
            Command::new("cat").stdin(Stdio::piped()).spawn()
        });
        lock.update_with(true, now + POLL, unexpected);
        assert!(lock.helper.is_some());
        let deadline = Instant::now() + Duration::from_secs(2);
        while lock.helper.is_some() {
            lock.update_with(false, Instant::now(), unexpected);
            assert!(Instant::now() < deadline, "helper did not exit on EOF");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn inhibitor_retries_missing_or_failed_helper_with_backoff() {
        let now = Instant::now();
        let mut lock = Inhibitor::default();
        lock.update_with(true, now, || Err(io::ErrorKind::NotFound.into()));
        lock.update_with(true, now + POLL, || panic!("retried too early"));
        let retry = now + Duration::from_secs(30);
        lock.update_with(true, retry, || {
            Command::new("false").stdin(Stdio::piped()).spawn()
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        assert!(lock.helper.is_some());
        while lock.helper.is_some() {
            lock.update_with(true, retry + POLL, || {
                panic!("retried failed helper too early")
            });
            assert!(Instant::now() < deadline, "helper did not exit");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lock.retry.unwrap() > retry + POLL);
    }

    #[test]
    fn wifi_barrier_waits_for_all_sessions_and_rejects_late_starts() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-wifi-pm-{}", std::process::id()));
        let marker = root.join("sleep");
        wait_for_release(&root, "Wi-Fi", Instant::now())?; // never started
        fs::create_dir(&root)?;
        let a = try_active_lock(&root, &marker)?.unwrap();
        let b = try_active_lock(&root, &marker)?.unwrap();
        fs::create_dir(&marker)?;
        assert!(try_active_lock(&root, &marker)?.is_none());
        drop(a);
        assert!(wait_for_release(&root, "Wi-Fi", Instant::now()).is_err());
        drop(b);
        wait_for_release(&root, "Wi-Fi", Instant::now() + Duration::from_secs(2))?;
        assert!(try_active_lock(&root, &marker)?.is_none());
        fs::remove_dir(&marker)?;
        assert!(try_active_lock(&root, &marker)?.is_some());
        fs::remove_dir(root)
    }

    #[test]
    fn sleep_barrier_and_wake_policy() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-pm-{}", std::process::id()));
        fs::create_dir(&root)?;
        let marker = root.join("sleep");
        let stop = AtomicBool::new(false);
        assert_eq!(wake_policy(&root)?, None);
        fs::create_dir(root.join("power"))?;
        for (value, expected) in [
            ("enabled\n", Some(true)),
            ("disabled\n", Some(false)),
            ("\n", None),
        ] {
            fs::write(root.join("power/wakeup"), value)?;
            assert_eq!(wake_policy(&root)?, expected);
        }

        let active = active_lock(&root, &marker, &stop)?.unwrap();
        fs::create_dir(&marker)?;
        let barrier = File::open(&root)?;
        assert!(matches!(
            barrier.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(active);
        drop(barrier);
        // Another test can fork with a copy of the lock until exec.
        // Exercise the same bounded wait as the system sleep hook.
        wait_for_release(&root, "adapter", Instant::now() + Duration::from_secs(2))?;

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
