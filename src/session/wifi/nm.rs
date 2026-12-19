//! Reserve the temporary AP and optionally a disconnected station during a run.
//! No saved connection or permanent managed setting is changed.
use super::{
    interface::{self, Link},
    netlink,
};
use std::{
    fs, io,
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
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
        let kind = match result.status.code() {
            Some(10) => io::ErrorKind::NotFound,
            _ => io::ErrorKind::Other,
        };
        return Err(io::Error::new(
            kind,
            format!(
                "nmcli failed: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            ),
        ));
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

#[derive(Debug, PartialEq)]
enum Reservation {
    Wait,
    Request,
    Ready,
}

#[derive(Clone, Copy, PartialEq)]
enum Claim {
    New,
    Requested,
    Udev,
}

// A newly discovered device may be "unmanaged" only until udev finishes.
// Setting managed=no at that point can succeed and still leave NM scanning
// on our AP. Check both NMDeviceState and NMDeviceStateReason.
fn ap_reservation(reply: Option<&str>, claim: Claim) -> io::Result<Reservation> {
    // NetworkManager can omit a Wi-Fi Direct group owner entirely.
    let Some(reply) = reply else {
        return Ok(if claim == Claim::Udev {
            Reservation::Ready
        } else {
            Reservation::Wait
        });
    };
    let mut fields = reply
        .lines()
        .map(|s| s.split_whitespace().next()?.parse::<u32>().ok());
    match (fields.next().flatten(), fields.next().flatten()) {
        (Some(10), Some(71)) => Ok(Reservation::Wait), // link not initialized
        (Some(10), Some(72 | 73)) => Err(io::Error::other(
            "NetworkManager is stopping or networking is disabled",
        )),
        (Some(10), Some(74..=77)) => Ok(Reservation::Ready), // config, explicit, settings or udev
        (Some(10), Some(0 | 3)) if claim != Claim::New => Ok(Reservation::Ready),
        (Some(10 | 20 | 30), Some(_)) => match claim {
            Claim::New => Ok(Reservation::Request),
            Claim::Requested => Ok(Reservation::Wait),
            Claim::Udev => Err(io::Error::other(
                "NetworkManager still controls the Wi-Fi Direct interface",
            )),
        },
        _ => Err(io::Error::other(
            "cannot confirm ownership of the temporary Wi-Fi AP",
        )),
    }
}

fn check_udev(path: &Path, name: &str, idx: u32) -> io::Result<()> {
    let result = Command::new("/usr/bin/udevadm")
        .args(["info", "--wait-for-initialization=2", "--query=property"])
        .arg(path)
        .process_group(0)
        .output()?;
    let properties = String::from_utf8_lossy(&result.stdout);
    if !result.status.success() || !reserved_by_udev(&properties, name, idx) {
        return Err(io::Error::other(
            "cannot verify ownership of the Wi-Fi Direct interface. Install the current Xax udev rules",
        ));
    }
    Ok(())
}

fn reserved_by_udev(properties: &str, name: &str, idx: u32) -> bool {
    [
        "DEVTYPE=wlan",
        "NM_UNMANAGED=1",
        &format!("INTERFACE={name}"),
        &format!("IFINDEX={idx}"),
    ]
    .iter()
    .all(|expected| properties.lines().any(|line| line == *expected))
}

pub(super) fn claim_ap(name: &str, idx: u32, group_owner: bool) -> io::Result<()> {
    if !Path::new("/run/NetworkManager/devices").is_dir() {
        return Ok(());
    }
    let path = Path::new("/sys/class/net").join(name);
    let mut claim = if group_owner {
        check_udev(&path, name, idx)?;
        Claim::Udev
    } else {
        Claim::New
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut first = true;
    while Instant::now() < deadline {
        let reply = nmcli(&["-g", "GENERAL.STATE,GENERAL.REASON", "device", "show", name]);
        if interface::index(&path)? != idx {
            return Err(io::Error::other("temporary Wi-Fi AP was replaced"));
        }
        let listed = match reply {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotConnected && first => return Ok(()),
            // Only nmcli exit 10 means the device is absent. ENOENT from
            // launching nmcli is an error regardless of the udev properties.
            Err(e) if e.kind() == io::ErrorKind::NotFound && e.raw_os_error().is_none() => None,
            Err(e) => return Err(e),
        };
        first = false;
        match ap_reservation(listed.as_deref(), claim)? {
            Reservation::Ready => return netlink::set_link(idx, false, None),
            Reservation::Request => {
                // Foreground runs can precede installation of the udev rule.
                nmcli(&["device", "set", name, "managed", "no"])?;
                claim = Claim::Requested;
            }
            Reservation::Wait => thread::sleep(Duration::from_millis(25)),
        }
    }
    Err(io::Error::other(format!(
        "NetworkManager did not release {name}"
    )))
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
    pending: bool,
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
            pending: true,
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

    pub fn restore(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.pending) {
            restore(self.name, self.index, self.marker.as_deref())?;
        }
        Ok(())
    }
}

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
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
    fn udev_reservation_belongs_to_one_initialized_wireless_link() {
        let properties = "INTERFACE=xax4ap\nDEVTYPE=wlan\nIFINDEX=13\nNM_UNMANAGED=1\n";
        let reserved = |lines: &str| reserved_by_udev(lines, "xax4ap", 13);
        assert!(reserved(properties));
        for (expected, other) in [
            ("xax4ap", "xax4rx"),
            ("IFINDEX=13", "IFINDEX=130"),
            ("DEVTYPE=wlan", "DEVTYPE=wwan"),
            ("NM_UNMANAGED=1", "NM_UNMANAGED=0"),
        ] {
            assert!(!reserved(&properties.replace(expected, other)));
            assert!(!reserved(&properties.replace(expected, "")));
        }
    }

    #[test]
    fn unlisted_group_owner_requires_verified_udev_ownership() -> io::Result<()> {
        use Claim::*;
        use Reservation::*;
        assert_eq!(ap_reservation(None, New)?, Wait);
        assert_eq!(ap_reservation(None, Requested)?, Wait);
        assert_eq!(ap_reservation(None, Udev)?, Ready);
        assert_eq!(ap_reservation(Some("10\n77"), Udev)?, Ready);
        assert_eq!(ap_reservation(Some("10\n71"), Udev)?, Wait);
        for reply in ["", "10\n72", "30\n42", "100\n0"] {
            assert!(ap_reservation(Some(reply), Udev).is_err());
        }
        Ok(())
    }

    #[test]
    fn ap_waits_for_udev_and_confirms_the_runtime_request() -> io::Result<()> {
        use Claim::*;
        use Reservation::*;
        let pending = Some("10 (unmanaged)\n71 (link not initialized)");
        let managed = Some("30 (disconnected)\n42 (supplicant available)");
        assert_eq!(ap_reservation(pending, New)?, Wait);
        assert_eq!(ap_reservation(pending, Requested)?, Wait);
        assert_eq!(ap_reservation(managed, New)?, Request);
        assert_eq!(ap_reservation(managed, Requested)?, Wait);
        assert_eq!(ap_reservation(Some("10\n75"), Requested)?, Ready);
        assert_eq!(ap_reservation(Some("10\n77"), New)?, Ready);
        assert_eq!(ap_reservation(Some("10\n70"), Requested)?, Wait);
        assert_eq!(ap_reservation(Some("10\n0"), New)?, Request);
        assert_eq!(ap_reservation(Some("10\n0"), Requested)?, Ready);
        for reply in [
            "",
            "10",
            "10\nunknown",
            "10\n72",
            "10\n73",
            "100 (connected)\n0",
        ] {
            assert!(ap_reservation(Some(reply), New).is_err());
        }
        Ok(())
    }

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
