//! Optional ownership of a disconnected NetworkManager station during a run.
//! No saved connection or permanent managed setting is changed.
use super::interface::{self, Link};
use std::{
    fs, io,
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn nmcli(args: &[&str]) -> io::Result<String> {
    let result = Command::new("/usr/bin/nmcli")
        .args(["--wait", "4", "--colors", "no"])
        .args(args)
        .env("LC_ALL", "C")
        // Ctrl-C belongs to Xax. Let an in-progress set/reset finish.
        .process_group(0)
        .output()?;
    if result.status.code() == Some(8) {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "NetworkManager is not running",
        ));
    }
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "nmcli failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

fn supports_reset(version: &str) -> bool {
    let mut parts = version.split('.').map(str::parse::<u32>);
    matches!((parts.next(), parts.next()), (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (1, 58))
}

fn state(name: &str) -> io::Result<u32> {
    nmcli(&["-g", "GENERAL.STATE", "device", "show", name])?
        .split_whitespace()
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| io::Error::other("cannot determine NetworkManager device state"))
}

// Only a disconnected, managed station can be borrowed. In particular,
// carrier may still be zero while a saved connection is activating.
#[derive(Debug, PartialEq)]
pub(super) enum Action {
    Leave,
    Wait,
    Pause,
    Share,
}

// Once the station has a connection, a later carrier loss belongs to
// NetworkManager. This remains true through a failed roam or dongle handoff.
// Only a new service run can borrow the disconnected station again.
#[derive(Default)]
pub(super) enum Sharing {
    #[default]
    Available,
    Connected,
    Failed(Option<(u32, u64)>),
}

impl Sharing {
    pub fn next(&mut self, station: &Path, name: &str) -> io::Result<Action> {
        let link = interface::link(station)?;
        if !self.eligible(link, || interface::connection(station))? {
            return Ok(Action::Wait);
        }
        automatic(name, link)
    }

    fn eligible(
        &mut self,
        link: Link,
        connection: impl FnOnce() -> io::Result<(u32, u64)>,
    ) -> io::Result<bool> {
        match link {
            Link::Blocked => return Ok(false),
            Link::Disconnected => return Ok(matches!(self, Self::Available)),
            Link::Connected => {}
        }
        if let Self::Failed(previous) = self {
            // If we lost the station during cleanup we have no baseline
            // for a safe retry. Leave the radio alone until restarted.
            let Some(previous) = previous else {
                return Ok(false);
            };
            if *previous == connection()? {
                return Ok(false);
            }
        }
        *self = Self::Connected;
        Ok(true)
    }

    pub fn failed(&mut self, station: &Path) {
        let link = interface::connection(station).inspect_err(|e| {
            eprintln!("Cannot track the Wi-Fi connection for automatic retry: {e}");
        });
        *self = Self::Failed(link.ok());
    }
}

fn action(
    link: Link,
    state: u32,
    disconnected: impl FnOnce() -> io::Result<Action>,
) -> io::Result<Action> {
    match (link, state) {
        (Link::Connected, 10 | 100) => Ok(Action::Share),
        (Link::Disconnected, 10) => Ok(Action::Leave),
        (Link::Disconnected, 30) => disconnected(),
        _ => Ok(Action::Wait),
    }
}

// Both client and daemon must support removing a runtime override.
// Forcing 'managed yes' on exit would set a new override.
fn reset_available() -> io::Result<bool> {
    let daemon = nmcli(&["-g", "VERSION", "general", "status"])?;
    Ok(supports_reset(&daemon)
        && nmcli(&["--version"])?
            .split_whitespace()
            .next_back()
            .is_some_and(supports_reset))
}

pub(super) fn automatic(name: &str, link: Link) -> io::Result<Action> {
    if link == Link::Blocked {
        return Ok(Action::Wait);
    }
    let state = if Path::new("/run/NetworkManager/devices").is_dir() {
        match state(name) {
            Err(e) if e.kind() == io::ErrorKind::NotConnected => 10,
            result => result?,
        }
    } else {
        10 // unmanaged
    };
    // A connecting card can spend several seconds without carrier. Poll
    // only its state until it is actually available to reserve.
    action(link, state, || {
        if !reset_available()? {
            Ok(Action::Leave)
        } else if nmcli(&["-g", "STARTUP", "general", "status"])? == "started" {
            Ok(Action::Pause)
        } else {
            Ok(Action::Wait)
        }
    })
}

pub(super) fn require_reset() -> io::Result<()> {
    if !reset_available()? {
        return Err(io::Error::other(
            "--pause-nm requires NetworkManager and nmcli 1.58+",
        ));
    }
    Ok(())
}

// The installed unit has a private runtime directory for this interface.
// Its stop hook also runs if Xax was killed before Drop could run.
pub(super) fn marker(name: &str, file: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(format!("/run/xax-wifi-{name}"));
    (std::env::var_os("RUNTIME_DIRECTORY")? == dir.as_os_str()).then(|| dir.join(file))
}

pub(super) fn restore_service(name: &str) -> io::Result<()> {
    let file = marker(name, "paused")
        .ok_or_else(|| io::Error::other("missing Wi-Fi service directory"))?;
    // A failed release must not prevent cleanup of the other mode.
    let shared = super::roam::restore_service(name);
    let saved = match fs::read_to_string(&file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return shared,
        result => result?,
    };
    restore(
        name,
        saved.trim().parse().map_err(io::Error::other)?,
        Some(&file),
    )?;
    shared
}

fn restore(name: &str, index: u32, file: Option<&Path>) -> io::Result<()> {
    let path = Path::new("/sys/class/net").join(name);
    if path.join("phy80211").try_exists()?
        && interface::index(&path)? == index
        && state(name)? == 10
    {
        nmcli(&["device", "set", name, "managed", "reset"])?;
        println!("NetworkManager runtime override removed from {name}.");
    }
    if let Some(path) = file {
        fs::remove_file(path)?;
    }
    Ok(())
}

pub(super) struct Pause<'a> {
    name: &'a str,
    index: u32,
    marker: Option<PathBuf>,
}

impl<'a> Pause<'a> {
    pub fn start(name: &'a str, index: u32) -> io::Result<Self> {
        let path = Path::new("/sys/class/net").join(name);
        if state(name)? != 30
            || interface::index(&path)? != index
            || interface::link(&path)? != Link::Disconnected
        {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "pausing scans needs a disconnected, managed Wi-Fi station",
            ));
        }
        // Arm cleanup before the operation in case its D-Bus reply is lost.
        let marker = marker(name, "paused");
        if let Some(path) = &marker {
            write!(fs::File::create_new(path)?, "{index}")?;
        }
        let guard = Self {
            name,
            index,
            marker,
        };
        nmcli(&["device", "set", name, "managed", "no"])?;
        if state(name)? != 10 || interface::index(&path)? != index {
            return Err(io::Error::other(
                "NetworkManager did not release the idle station",
            ));
        }
        println!("NetworkManager paused on {name} for this session.");
        Ok(guard)
    }
}

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        if let Err(e) = restore(self.name, self.index, self.marker.as_deref()) {
            eprintln!(
                "Could not restore {}: {e}. Check the interface before running sudo nmcli device set {} managed reset",
                self.name, self.name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_shared_connection_never_becomes_a_dedicated_card() -> io::Result<()> {
        let mut sharing = Sharing::default();
        let never = || panic!("no link counter needed");
        assert!(sharing.eligible(Link::Disconnected, never)?);
        assert!(sharing.eligible(Link::Connected, never)?);
        // A carrier drop can happen before the guard returns, while the
        // receiver has priority, or after a failed attempt to return to 6 GHz.
        for state in [Sharing::Connected, Sharing::Failed(Some((3, 34)))] {
            sharing = state;
            assert!(!sharing.eligible(Link::Blocked, never)?);
            assert!(!sharing.eligible(Link::Disconnected, never)?);
            assert!(sharing.eligible(Link::Connected, || Ok((3, 36)))?);
            assert!(!sharing.eligible(Link::Disconnected, never)?);
        }
        sharing = Sharing::Failed(Some((3, 34)));
        assert!(
            sharing
                .eligible(Link::Connected, || Err(io::ErrorKind::NotFound.into()))
                .is_err()
        );
        assert!(!sharing.eligible(Link::Disconnected, never)?);
        assert!(!sharing.eligible(Link::Connected, || Ok((3, 34)))?);
        assert!(sharing.eligible(Link::Connected, || Ok((4, 34)))?);
        sharing = Sharing::Failed(None);
        assert!(!sharing.eligible(Link::Connected, never)?);
        assert!(!sharing.eligible(Link::Disconnected, never)?);
        Ok(())
    }

    #[test]
    fn automatic_pause_only_borrows_a_disconnected_managed_station() {
        let never = || panic!("only a disconnected card can be reserved");
        assert_eq!(
            action(Link::Disconnected, 10, never).unwrap(),
            Action::Leave
        );
        for state in [0, 20, 40, 50, 60, 70, 80, 90, 100, 110, 120] {
            assert_eq!(
                action(Link::Disconnected, state, never).unwrap(),
                Action::Wait
            );
        }
        assert_eq!(
            action(Link::Disconnected, 30, || Ok(Action::Pause)).unwrap(),
            Action::Pause
        );
        for state in [0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120] {
            assert_eq!(action(Link::Blocked, state, never).unwrap(), Action::Wait);
            let expected = if matches!(state, 10 | 100) {
                Action::Share
            } else {
                Action::Wait
            };
            assert_eq!(action(Link::Connected, state, never).unwrap(), expected);
        }
    }

    #[test]
    fn pause_requires_runtime_reset_support() {
        for version in ["", "1", "1.56.2", "unknown", "1.5.80"] {
            assert!(!supports_reset(version));
        }
        for version in ["1.58.0", "1.58.1-3.fc45", "1.60.0", "2.0.0"] {
            assert!(supports_reset(version));
        }
    }
}
