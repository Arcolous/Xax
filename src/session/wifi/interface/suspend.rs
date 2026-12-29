// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Keep the AP owner alive across one systemd sleep marker. The normal
//! teardown path still owns the sleep lock if any preparation step fails.
use super::*;
use crate::power;

fn check_request(marker: &Path, stop: &AtomicBool, supplement: bool) -> io::Result<()> {
    if !marker.is_dir() || stop.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if supplement && crate::watch::dongle_present(&crate::usb::adapters()?) {
        return Err(io::Error::other(
            "Xbox receiver connected during sleep preparation",
        ));
    }
    Ok(())
}

pub(super) fn wait(
    active: &mut Option<fs::File>,
    marker: &Path,
    stop: &AtomicBool,
    supplement: bool,
    deadline: Instant,
) -> io::Result<()> {
    check_request(marker, stop, supplement)?;
    // A missing marker, interrupted arm or failed readback must never
    // release this lock early. The sleep helper can now finish.
    drop(active.take().ok_or_else(invalid)?);
    while marker.try_exists()? {
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // CLOCK_MONOTONIC stops during suspend. Bound *awake* time in
        // case the sleep helper or the transition gets stuck.
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "sleep marker did not clear",
            ));
        }
        thread::sleep(power::POLL);
    }
    Ok(())
}

impl Interfaces {
    fn monitor_up(&self, up: bool) -> io::Result<()> {
        let info = query(&self.nl, self.monitor)?;
        if number(&info, WIPHY) != Some(self.channels.phy) || number(&info, IFTYPE) != Some(MONITOR)
        {
            return Err(invalid());
        }
        netlink::set_link(self.monitor, up, None)
    }

    pub(in crate::session::wifi) fn sleep(
        &self,
        trigger: wow::Trigger,
        active: &mut Option<fs::File>,
        stop: &AtomicBool,
        supplement: bool,
        testing: bool,
    ) -> io::Result<()> {
        let marker = Path::new(power::SLEEP);
        check_request(marker, stop, supplement)?;
        let phy = self.channels.phy;
        if self.channels.ap_role != AP {
            return Err(io::Error::other("wake requires an AP"));
        }
        self.check()?;
        self.pairing(false)?;
        // No queued frames or extra running monitor vdev during sleep.
        self.monitor_up(false)?;
        self.check()?;
        check_request(marker, stop, supplement)?;
        let report = wow::with_trigger(&self.nl, phy, trigger, || {
            self.check()?;
            let before = evidence::Before::capture(phy);
            if testing && let Err(e) = before.as_ref() {
                return Err(io::Error::other(format!(
                    "cannot verify a suspend cycle: {e}"
                )));
            }
            println!("Experimental Wi-Fi wake armed on phy{phy} ({trigger}).");
            wait(
                active,
                marker,
                stop,
                supplement,
                Instant::now() + Duration::from_secs(90),
            )?;
            // Linux can clear the event counter when wake is disabled.
            Ok(before.and_then(evidence::Before::finish))
        })?;
        println!("WoWLAN and hardware wake policy restored.");
        match report {
            Ok(report) => println!("{report}"),
            Err(e) if testing => return Err(e),
            Err(e) => eprintln!("Cannot verify Wi-Fi suspend: {e}"),
        }
        self.check()
            .map_err(|e| io::Error::other(format!("Xbox AP after resume: {e}")))?;
        if testing {
            self.monitor_up(true)?;
            self.check()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_prepared_sleep_releases_the_barrier_before_resume() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("xax-wifi-arm-{}", std::process::id()));
        fs::create_dir(&root)?;
        let marker = root.join("sleep");
        let stop = AtomicBool::new(false);
        let mut active = power::try_active_lock(&root, &marker)?;
        let barrier = fs::File::open(&root)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        assert!(wait(&mut active, &marker, &stop, false, deadline).is_err());
        fs::create_dir(&marker)?;
        stop.store(true, Ordering::Relaxed);
        assert!(wait(&mut active, &marker, &stop, false, deadline).is_err());
        assert!(matches!(
            barrier.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        stop.store(false, Ordering::Relaxed);
        thread::scope(|scope| {
            scope.spawn(|| {
                while barrier.try_lock().is_err() {
                    assert!(Instant::now() < deadline);
                    thread::yield_now();
                }
                assert!(power::try_active_lock(&root, &marker).unwrap().is_none());
                fs::remove_dir(&marker).unwrap();
            });
            wait(&mut active, &marker, &stop, false, deadline)
        })?;
        assert!(active.is_none());
        drop(barrier);
        active = power::try_active_lock(&root, &marker)?;
        fs::create_dir(&marker)?;
        assert_eq!(
            wait(&mut active, &marker, &stop, false, Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert!(active.is_none());
        fs::remove_dir_all(root)
    }
}
