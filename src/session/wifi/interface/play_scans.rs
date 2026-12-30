// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Explicit network-list refreshes bypass the supplicant's bgscan timer.
//! Watch their start on the station thread, never on the input/audio path.
use super::*;
use discovery::Event;
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
    sys::socket::{self, NetlinkAddr},
};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

struct Listener {
    nl: Nl80211,
    events: OwnedFd,
}

impl Listener {
    fn open() -> io::Result<Self> {
        let nl = Nl80211::open()?;
        let events = discovery::subscribe(&nl)?;
        Ok(Self { nl, events })
    }

    fn refresh(&self, phy: u32, parent: u32) -> io::Result<bool> {
        let mut bytes = [0u8; 8192];
        let mut refresh = false;
        // A delayed watcher might see both start and completion. Drain
        // the queue before acting. Ignore stale or overflowing batches.
        for _ in 0..32 {
            match socket::recvfrom::<NetlinkAddr>(self.events.as_raw_fd(), &mut bytes) {
                Ok((len, Some(addr))) if addr.pid() == 0 => {
                    if let Some(event) =
                        discovery::event(&bytes[..len], self.nl.family, phy, parent)
                    {
                        refresh = event == Event::Refresh;
                    }
                }
                Ok(_) => (),
                Err(Errno::EAGAIN) => return Ok(refresh),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(false)
    }
}

#[derive(Default)]
pub(super) struct Protection {
    listener: Option<Listener>,
    disabled: bool,
    last: Option<Instant>,
}

fn playing(channels: &Channels, guard: &Guard) -> bool {
    guard.playing.load(Ordering::Relaxed)
        && guard.protect_scans.load(Ordering::Relaxed)
        && channels.station.sharing()
        && !guard.ended()
        && !Path::new(crate::power::SLEEP).exists()
}

fn ready(fd: &PollFd<'_>) -> bool {
    fd.revents().is_some_and(|flags| !flags.is_empty())
}

impl Protection {
    // A failed subscription or rejected D-Bus method must not stop Xax,
    // change station ownership or spin on an unsupported driver.
    fn disable(&mut self, e: io::Error) {
        self.listener = None;
        self.disabled = true;
        eprintln!("Leaving explicit Wi-Fi scans enabled ({e}).");
    }

    pub(super) fn wait(
        &mut self,
        stop: &UnixStream,
        interval: Duration,
        channels: &Channels,
        guard: &Guard,
        connection: Option<&roam::SharedConnection>,
    ) -> io::Result<bool> {
        let active = connection.is_some() && playing(channels, guard);
        if !active {
            self.listener = None;
            self.last = None;
        } else if !self.disabled && self.listener.is_none() {
            match Listener::open() {
                Ok(listener) => self.listener = Some(listener),
                Err(e) => self.disable(e),
            }
        }
        let mut fds = [
            PollFd::new(stop.as_fd(), PollFlags::POLLIN),
            PollFd::new(
                self.listener
                    .as_ref()
                    .map_or(stop.as_fd(), |s| s.events.as_fd()),
                PollFlags::POLLIN,
            ),
        ];
        let n = if self.listener.is_some() { 2 } else { 1 };
        match poll(&mut fds[..n], interval.as_millis() as u16) {
            Err(Errno::EINTR) | Ok(0) => return Ok(false),
            Err(e) => return Err(e.into()),
            Ok(_) if ready(&fds[0]) => return Ok(true),
            _ => (),
        }
        if let (Some(listener), Some(connection)) = (&self.listener, connection) {
            let now = Instant::now();
            if ready(&fds[1])
                && !fds[1]
                    .revents()
                    .is_some_and(|f| f.contains(PollFlags::POLLIN))
            {
                self.disable(io::ErrorKind::BrokenPipe.into());
                return Ok(false);
            }
            let refresh = match listener.refresh(channels.phy, channels.parent) {
                Ok(value) => value,
                Err(e) => {
                    self.disable(e);
                    return Ok(false);
                }
            };
            if refresh
                && self
                    .last
                    .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(5))
                && playing(channels, guard)
                && health::strong_station(&listener.nl, channels.parent)
            {
                self.last = Some(now);
                // The kernel can announce a start before Scanning becomes
                // visible on D-Bus. Allow one recheck for that *same* scan.
                // A completion, replacement scan or shutdown wins the race.
                let result = check_refresh(
                    || health::strong_station(&listener.nl, channels.parent),
                    |ms| {
                        poll(&mut fds, ms) == Ok(0)
                            && playing(channels, guard)
                            && now.elapsed() < Duration::from_millis(250)
                    },
                    |current| connection.stop_refresh(current),
                );
                match result {
                    Ok(true) => println!(
                        "Requested an end to the network list scan during controller play."
                    ),
                    Ok(false) => (),
                    Err(e) => self.disable(e),
                }
            }
        }
        Ok(false)
    }
}

fn check_refresh(
    strong: impl Fn() -> bool,
    mut quiet: impl FnMut(u16) -> bool,
    mut stop: impl FnMut(&mut dyn FnMut() -> bool) -> io::Result<bool>,
) -> io::Result<bool> {
    if stop(&mut || quiet(0))? {
        return Ok(true);
    }
    if !quiet(40) || !strong() {
        return Ok(false);
    }
    stop(&mut || quiet(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_scans_recheck_pending_state_only_for_the_same_active_refresh() -> io::Result<()> {
        // The first query races Scanning. Verify the second query is
        // cancelled by a new event, loss of signal or a stopped session.
        for (quiet, strong, expected) in [
            (true, true, true),
            (false, true, false),
            (true, false, false),
        ] {
            let mut calls = 0;
            let result = check_refresh(
                || strong,
                |_| quiet,
                |current| {
                    calls += 1;
                    Ok(calls == 2 && current())
                },
            )?;
            assert_eq!(result, expected);
            assert_eq!(calls, if expected { 2 } else { 1 });
        }
        let mut calls = 0;
        assert!(!check_refresh(
            || true,
            |ms| ms != 0,
            |current| {
                calls += 1;
                Ok(calls == 2 && current())
            }
        )?);
        assert_eq!(calls, 2);
        assert!(check_refresh(
            || panic!(),
            |ms| ms == 0,
            |current| Ok(current())
        )?);
        assert!(
            check_refresh(
                || panic!(),
                |_| panic!(),
                |_| Err(io::ErrorKind::Unsupported.into())
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn play_scans_require_play_and_sharing_and_wake_on_shutdown() -> io::Result<()> {
        for (handoff, xbox) in [
            (nm::Handoff::SameChannel, 149),
            (nm::Handoff::AudioTrial, 44),
        ] {
            let mut channels = Channels {
                preference: roam::Preference::default(),
                parent: 23,
                phy: 5,
                station: Station::shared(
                    "wl-card".into(),
                    Some(25),
                    nm::StationWatch::new(handoff).with_station(Some(149)),
                ),
                ap: 24,
                ap_role: P2P_GO,
                mac: [2; 6],
                channel: Arc::new(Mutex::new(xbox)),
            };
            let guard = Guard::new(channels.station.watch().cloned());
            assert!(!playing(&channels, &guard));
            guard.playing.store(true, Ordering::Relaxed);
            assert!(!playing(&channels, &guard)); // foreground or diagnostic
            guard.protect_scans.store(true, Ordering::Relaxed);
            assert!(playing(&channels, &guard));
            guard.playing.store(false, Ordering::Relaxed);
            assert!(!playing(&channels, &guard));
            guard.playing.store(true, Ordering::Relaxed);
            // No NetworkManager lease means no subscription or D-Bus calls.
            let (done, rx) = UnixStream::pair()?;
            let mut p = Protection::default();
            assert!(!p.wait(&rx, Duration::ZERO, &channels, &guard, None)?);
            assert!(p.listener.is_none() && !p.disabled);
            drop(done);
            assert!(p.wait(&rx, Duration::ZERO, &channels, &guard, None)?);
            guard.end.store(true, Ordering::Relaxed);
            assert!(!playing(&channels, &guard));
            guard.end.store(false, Ordering::Relaxed);
            channels.station = Station::Exclusive;
            assert!(!playing(&channels, &guard));
        }
        Ok(())
    }
}
