// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Reserve the temporary AP and optionally a disconnected station during a run.
//! No saved connection or permanent managed setting is changed.
mod scans;
use super::{
    interface::{self, Admission, Link, Mode},
    netlink,
};
use crate::status::{Retry, WifiState};
use futures_lite::{StreamExt, future};
pub(super) use scans::OfflineScans;
use std::{
    fs, io,
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use zbus::{OwnedObjectPath, Proxy, fdo};

fn network_manager_present() -> bool {
    Path::new("/run/NetworkManager/devices").is_dir()
}

pub(super) fn nmcli(args: &[&str]) -> io::Result<String> {
    nmcli_wait("4", args)
}

pub(super) fn nmcli_wait(seconds: &str, args: &[&str]) -> io::Result<String> {
    // NixOS installs system packages in its active system profile.
    // The privileged driver must never search the caller's PATH.
    let command = if Path::new("/usr/bin/nmcli").try_exists()? {
        "/usr/bin/nmcli"
    } else {
        "/run/current-system/sw/bin/nmcli"
    };
    let result = Command::new(command)
        .args(["--wait", seconds, "--colors", "no"])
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
    if !network_manager_present() {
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
}

// Standby is polled by the existing card watcher. Two matching samples
// after a change prevent a transient channel switch from starting a radio.
pub(super) struct Recheck {
    failed: Admission,
    candidate: Option<Admission>,
    next: Instant,
}

impl Recheck {
    fn changed(&mut self, now: Instant, read: impl FnOnce() -> io::Result<Admission>) -> bool {
        if now < self.next {
            return false;
        }
        let next = read().ok().filter(|sample| *sample != self.failed);
        self.next = now + Duration::from_secs(if next.is_some() { 1 } else { 3 });
        let stable = next.is_some() && self.candidate == next;
        self.candidate = next;
        stable
    }
}

fn failure(error: &io::Error, admission: Option<Admission>) -> WifiState {
    let retry = match admission {
        Some(Admission::Channel { .. }) => Retry::ChannelChange,
        Some(Admission::Occupied { .. }) => Retry::InterfaceChange,
        None => Retry::LinkChange,
    };
    WifiState::Failed {
        reason: error.to_string(),
        retry,
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    Start(Mode),
    Wait(WifiState),
}

// Suppress repeated setup failures only on the link that failed. A change
// in either direction gives the other shared-mode session a fresh start.
#[derive(Default)]
pub(super) enum Sharing {
    #[default]
    Ready,
    CarrierLost {
        station: (u32, u64),
        first: Instant,
        last: Instant,
    },
    Failed(Link, Option<(u32, u64)>, Option<Recheck>, WifiState),
}

impl Sharing {
    pub fn next(&mut self, station: &Path, name: &str) -> io::Result<Decision> {
        self.next_at(station, name, Instant::now())
    }

    fn next_at(&mut self, station: &Path, name: &str, now: Instant) -> io::Result<Decision> {
        let link = interface::link(station)?;
        if !self.eligible(link, || interface::connection(station))? {
            if link == Link::Blocked {
                return Ok(Decision::Wait(WifiState::Blocked));
            }
            if let Self::Failed(_, previous, recheck, reason) = self {
                let changed = match (previous, recheck) {
                    (Some((parent, _)), Some(check)) => {
                        let failed = check.failed;
                        check.changed(now, || failed.current(station, *parent))
                    }
                    _ => false,
                };
                if !changed {
                    return Ok(Decision::Wait(reason.clone()));
                }
                *self = Self::Ready;
            }
        }
        let state = device_state(name)?;
        if link == Link::Disconnected
            && self.reconnecting(state, now, || interface::connection(station))
        {
            return Ok(Decision::Wait(WifiState::Recovering));
        }
        Ok(match Self::select(link, state, started)? {
            Some(mode) => Decision::Start(mode),
            None => Decision::Wait(WifiState::WaitingForNetwork),
        })
    }

    // After beacon loss NetworkManager can still report ACTIVATED with
    // carrier down, even across a service restart. Its first DISCONNECTED
    // can be between scans. In the Intel trace activation began 29.9 s
    // later. Keep the radio free for that retry without requesting scans.
    fn reconnecting(
        &mut self,
        state: u32,
        now: Instant,
        connection: impl FnOnce() -> io::Result<(u32, u64)>,
    ) -> bool {
        const RETRY_WINDOW: Duration = Duration::from_secs(32);
        if let Self::CarrierLost { first, last, .. } = self {
            if state == 100 {
                *last = now;
                return false;
            }
            // Ignore a single out-of-sync reading and explicit deactivation.
            // Idle polls and failed activations cannot extend this window.
            if matches!(state, 30 | 40..=90 | 120)
                && last.duration_since(*first) >= Duration::from_secs(1)
                && now.duration_since(*last) < RETRY_WINDOW
            {
                return true;
            }
            *self = Self::Ready;
        } else if state == 100
            && let Ok(station) = connection()
        {
            *self = Self::CarrierLost {
                station,
                first: now,
                last: now,
            };
        }
        false
    }

    fn select(
        link: Link,
        state: u32,
        started: impl FnOnce() -> io::Result<bool>,
    ) -> io::Result<Option<Mode>> {
        // Carrier alone cannot distinguish an idle card from an activation.
        // Give boot-time auto-connect priority before starting any beacons.
        Ok(match (link, state) {
            (Link::Connected, 10 | 100) => Some(Mode::Share),
            (Link::Disconnected, 10) => Some(Mode::Independent),
            (Link::Disconnected, 30) if started()? => Some(Mode::Independent),
            _ => None,
        })
    }

    fn eligible(
        &mut self,
        link: Link,
        connection: impl FnOnce() -> io::Result<(u32, u64)>,
    ) -> io::Result<bool> {
        if let Self::CarrierLost { station, .. } = self {
            if link != Link::Disconnected || connection().ok() != Some(*station) {
                *self = Self::Ready;
            }
            return Ok(link != Link::Blocked);
        }
        if link == Link::Blocked {
            if let Self::Failed(_, _, Some(recheck), _) = self {
                recheck.candidate = None;
            }
            return Ok(false);
        }
        if let Self::Failed(failed, previous, ..) = self
            && *failed == link
        {
            // If we lost the station during cleanup we have no baseline
            // for a safe retry. Wait for a different link state.
            let Some(previous) = previous else {
                return Ok(false);
            };
            if *previous == connection()? {
                return Ok(false);
            }
        }
        *self = Self::Ready;
        Ok(true)
    }

    // Store the reason with the retry condition. Without a connection
    // identity it is unsafe to resume on a channel or interface change.
    pub fn failed(
        &mut self,
        station: &Path,
        attempted: Link,
        admission: Option<Admission>,
        error: &io::Error,
    ) -> WifiState {
        let link = interface::connection(station).inspect_err(|e| {
            eprintln!("Cannot track the Wi-Fi connection for automatic retry: {e}");
        });
        let admission = admission.filter(|_| link.is_ok());
        let recheck = admission.map(|failed| Recheck {
            failed,
            candidate: None,
            next: Instant::now() + Duration::from_secs(1),
        });
        let reason = failure(error, admission);
        *self = Self::Failed(attempted, link.ok(), recheck, reason.clone());
        reason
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

pub(super) fn device_state(name: &str) -> io::Result<u32> {
    if network_manager_present() {
        match state(name) {
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(10),
            result => result,
        }
    } else {
        Ok(10) // unmanaged
    }
}

fn started() -> io::Result<bool> {
    Ok(nmcli(&["-g", "STARTUP", "general", "status"])? == "started")
}

// Watch the station before creating an independent AP. Only a radio with
// a second channel context can let NetworkManager associate freely while
// we keep a live controller on the existing channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    Sharing,
    Idle,
    Connecting,
    Activated,
    End,
}

const SHARING: u8 = 0;
const END: u8 = u8::MAX;

// The second channel context must be available to the *current* Xbox
// role. Some devices can tolerate activation but need to share one
// channel once the station has associated.
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) enum Handoff {
    #[default]
    Release,
    // Startup only. The trial owns the initial discovery timeout.
    AudioTrial,
    SameChannel,
    Separate(Vec<u8>),
}

impl Handoff {
    pub fn allows(&self, xbox: u8, station: u8) -> bool {
        xbox != 0
            && match self {
                Self::Release | Self::AudioTrial => false,
                Self::SameChannel => station == xbox,
                Self::Separate(channels) => channels.contains(&xbox) && channels.contains(&station),
            }
    }
}

#[derive(Default)]
struct State {
    // NetworkManager device state during independent use and activation.
    device: AtomicU8,
    pausing: AtomicBool,
    live_channel: AtomicU8,
    handoff: Handoff,
    // Zero means the station shares the Xbox channel. A separate station
    // can be selected at startup or during a live controller handoff.
    station_channel: AtomicU8,
}

// Use the device's current selection, never a saved network, an earlier
// scan result or the previous activation. Read both properties afresh from
// the same NetworkManager owner that sent StateChanged.
async fn target_frequency(device: &Proxy<'static>) -> zbus::Result<Option<u32>> {
    use zbus::proxy::{Builder, CacheProperties};
    let base = Builder::<Proxy<'_>>::new(device.connection())
        .destination(device.destination().clone())
        .cache_properties(CacheProperties::No);
    let wifi = base
        .clone()
        .path(device.path().clone())
        .interface("org.freedesktop.NetworkManager.Device.Wireless")
        .build()
        .await?;
    let ap: OwnedObjectPath = wifi.get_property("ActiveAccessPoint").await?;
    if ap.as_str() == "/" {
        return Ok(None);
    }
    let access = base
        .path(ap)
        .interface("org.freedesktop.NetworkManager.AccessPoint")
        .build()
        .await?;
    access.get_property::<u32>("Frequency").await.map(Some)
}

impl State {
    async fn confirm_target(&self, device: &Proxy<'static>, stage: u32) -> bool {
        let channel = self.live_channel.load(Ordering::Acquire);
        if channel == 0 {
            return false;
        }
        let target =
            tokio::time::timeout(Duration::from_millis(150), target_frequency(device)).await;
        match target {
            Ok(Ok(Some(mhz)))
                if let Some(selected) = interface::xbox_channel(mhz)
                    && self.handoff.allows(channel, selected) =>
            {
                self.station_channel.store(selected, Ordering::Release);
                return true;
            }
            Ok(Ok(Some(mhz))) => eprintln!(
                "Releasing the Xbox AP on channel {channel}. Wi-Fi selected {mhz} MHz in state {stage}."
            ),
            _ => eprintln!(
                "Releasing the Xbox AP. Wi-Fi did not confirm channel {channel} in state {stage}."
            ),
        }
        false
    }

    async fn follow(&self, device: &Proxy<'static>, old: u32, new: u32) -> bool {
        let channel = self.live_channel.load(Ordering::Acquire);
        if (old, new) == (30, 10) && self.pausing.swap(false, Ordering::AcqRel) {
            return self
                .device
                .compare_exchange(30, 10, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        }
        if matches!(self.handoff, Handoff::Release | Handoff::AudioTrial)
            || channel == 0
            || u32::from(self.device.load(Ordering::Acquire)) != old
        {
            return false;
        }
        match (old, new) {
            // Returning an unmanaged station to NetworkManager does not
            // select a network. Keep the controller AP through this step.
            (10, 20 | 30) | (20, 30) => {}
            // Freeze tuning at PREPARE. The AP proposed before association
            // can be on another band, even through CONFIG and NEED_AUTH.
            (30, 40) | (40, 50) | (50, 60) | (60, 40) => {}
            (50 | 70 | 80 | 90, 70 | 80 | 90 | 100) if new > old => {
                // Check at the first IP stage and every subsequent step,
                // including a direct jump from CONFIG to ACTIVATED.
                if !self.confirm_target(device, new).await {
                    return false;
                }
            }
            _ => return false,
        }
        self.device.store(new as u8, Ordering::Release);
        self.live_channel.load(Ordering::Acquire) == channel
    }
}

pub(super) struct StationWatch {
    state: Arc<State>,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
}

impl StationWatch {
    pub fn new(handoff: Handoff) -> Self {
        Self {
            state: Arc::new(State {
                handoff,
                ..State::default()
            }),
            runtime: Mutex::default(),
        }
    }

    pub fn with_station(self, station: Option<u8>) -> Self {
        if let Some(channel) = station {
            self.state.station_channel.store(channel, Ordering::Release);
        }
        self
    }

    pub fn controller(&self, channel: Option<u8>) {
        self.state
            .live_channel
            .store(channel.unwrap_or(0), Ordering::Release);
    }

    pub fn live_channel(&self) -> Option<u8> {
        match self.state.live_channel.load(Ordering::Acquire) {
            0 => None,
            channel => Some(channel),
        }
    }

    pub fn station_channel(&self, xbox: u8) -> u8 {
        match self.state.station_channel.load(Ordering::Acquire) {
            0 => xbox,
            selected => selected,
        }
    }

    pub fn allows(&self, xbox: u8, station: u8) -> bool {
        self.state.handoff.allows(xbox, station)
    }

    pub fn audio_trial(&self) -> bool {
        self.state.handoff == Handoff::AudioTrial
    }

    // A live handoff already checked both frequencies. A separate start
    // captured NO_IR at startup, which can change without a station roam.
    pub fn rejoin_when_idle(&self, xbox: u8, permitted: impl FnOnce(u8) -> bool) -> bool {
        let station = self.station_channel(xbox);
        !self.audio_trial()
            && station != xbox
            && self.live_channel().is_none()
            && (self.allows(xbox, station) || permitted(station))
    }

    // The kernel can report association before NetworkManager settles on
    // a BSS. Once activated, require the exact verified station frequency.
    pub fn expected(&self, xbox: u8, observed: Option<u32>) -> io::Result<Option<u32>> {
        match self.phase() {
            Phase::Idle => Ok(None),
            Phase::Connecting
                if observed.is_none_or(|mhz| {
                    interface::xbox_channel(mhz).is_some_and(|ch| self.allows(xbox, ch))
                }) =>
            {
                Ok(observed)
            }
            Phase::Activated | Phase::Sharing => {
                Ok(Some(interface::frequency(self.station_channel(xbox))))
            }
            Phase::Connecting | Phase::End => Err(super::station_changed()),
        }
    }

    // An optional same-network move can complete between NetworkManager's
    // final state signal and the kernel checks before resume.
    pub fn moved(&self, station: u8) -> io::Result<()> {
        if self.phase() != Phase::Activated
            || !self
                .live_channel()
                .is_some_and(|xbox| self.allows(xbox, station))
        {
            return Err(super::station_changed());
        }
        self.state.station_channel.store(station, Ordering::Release);
        Ok(())
    }

    pub fn phase(&self) -> Phase {
        match self.state.device.load(Ordering::Acquire) {
            SHARING => Phase::Sharing,
            10 | 30 => Phase::Idle,
            _ if self.live_channel().is_none() => Phase::End,
            20 | 40 | 50 | 60 | 70 | 80 | 90 => Phase::Connecting,
            100 => Phase::Activated,
            _ => Phase::End,
        }
    }

    pub fn start(&self, name: &str) -> io::Result<()> {
        // At boot the bus can be ready before NetworkManager registers.
        let mut runtime = self.runtime.lock().unwrap();
        if self.phase() != Phase::Sharing || self.audio_trial() {
            return Err(super::station_changed());
        }
        self.state.station_channel.store(0, Ordering::Release);
        if network_manager_present() || Path::new("/run/dbus/system_bus_socket").exists() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()?;
            let idle = rt
                .block_on(async {
                    tokio::time::timeout(
                        Duration::from_secs(4),
                        Self::subscribe(name, self.state.clone()),
                    )
                    .await
                })
                .map_err(|_| io::ErrorKind::TimedOut)?
                .map_err(io::Error::other)?;
            if !idle {
                return Err(super::station_changed());
            }
            *runtime = Some(rt);
        } else {
            self.state.device.store(10, Ordering::Release);
        }
        Ok(())
    }

    // Only after both the manager and kernel confirm the station channel.
    pub fn resume(&self) -> io::Result<()> {
        let mut runtime = self.runtime.lock().unwrap();
        if self.phase() != Phase::Activated {
            return Err(super::station_changed());
        }
        // Stop the old subscription before another disconnect can arm one.
        runtime.take();
        self.state
            .device
            .compare_exchange(100, SHARING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| super::station_changed())?;
        Ok(())
    }

    async fn subscribe(name: &str, state: Arc<State>) -> zbus::Result<bool> {
        const NM: &str = "org.freedesktop.NetworkManager";
        let bus = zbus::Connection::system().await?;
        let dbus = fdo::DBusProxy::new(&bus).await?;
        let mut owner = dbus
            .receive_name_owner_changed_with_args(&[(0, NM)])
            .await?;
        // Never activate NetworkManager or address a replacement daemon.
        let service = match dbus.get_name_owner(NM.try_into()?).await {
            Ok(service) => service,
            Err(fdo::Error::NameHasNoOwner(_)) => {
                state.device.store(10, Ordering::Release);
                tokio::spawn(async move {
                    owner.next().await;
                    state.device.store(END, Ordering::Release);
                });
                return Ok(true);
            }
            Err(e) => return Err(e.into()),
        };
        let manager =
            Proxy::new(&bus, service.clone(), "/org/freedesktop/NetworkManager", NM).await?;
        let path: OwnedObjectPath = manager.call("GetDeviceByIpIface", &name).await?;
        let device =
            Proxy::new(&bus, service, path, "org.freedesktop.NetworkManager.Device").await?;
        let mut changes = device.receive_signal("StateChanged").await?;
        let current: u32 = device.get_property("State").await?;
        if current != 10 && (current != 30 || manager.get_property::<bool>("Startup").await?) {
            return Ok(false);
        }
        state.device.store(current as u8, Ordering::Release);
        tokio::spawn(async move {
            let follow = async {
                let mut requested_auth = false;
                loop {
                    // Bound re-management and association independently of
                    // the packet loop. No D-Bus method changes station state.
                    let stage = state.device.load(Ordering::Acquire);
                    let timeout = match stage {
                        20 | 40 | 60 => Some(Duration::from_secs(1)),
                        50 | 70 | 80 | 90 => Some(Duration::from_secs(8)),
                        _ => None,
                    };
                    let next = async {
                        if stage == 50 {
                            // Give the supplicant up to one second to settle
                            // on a BSS. A signal ends the wait immediately.
                            // Only a compatible target earns the rest of CONFIG's
                            // existing deadline. Kernel channel checks continue.
                            if let Ok(message) =
                                tokio::time::timeout(Duration::from_secs(1), changes.next()).await
                            {
                                return message;
                            }
                            if !state.confirm_target(&device, 50).await {
                                return None;
                            }
                        }
                        changes.next().await
                    };
                    let message = match timeout {
                        Some(limit) => tokio::time::timeout(limit, next).await.ok().flatten(),
                        None => next.await,
                    };
                    let Some(message) = message else { break };
                    let Ok((new, old, _)) = message.body().deserialize::<(u32, u32, u32)>() else {
                        break;
                    };
                    // A second request means credentials were not accepted.
                    // Leave any interactive authentication to NetworkManager.
                    if new == 60 && std::mem::replace(&mut requested_auth, true) {
                        break;
                    }
                    if !state.follow(&device, old, new).await {
                        break;
                    }
                }
            };
            future::or(follow, async {
                owner.next().await;
            })
            .await;
            state.device.store(END, Ordering::Release);
        });
        Ok(true)
    }

    pub fn check(&self) -> io::Result<()> {
        let phase = self.phase();
        if phase == Phase::End
            || (phase == Phase::Idle
                && self.runtime.lock().unwrap().is_none()
                && network_manager_present())
        {
            return Err(super::station_changed());
        }
        Ok(())
    }
}

pub(super) fn dedicated(name: &str, link: Link) -> io::Result<Action> {
    if link != Link::Disconnected {
        return Ok(Action::Wait);
    }
    Ok(match device_state(name)? {
        10 => Action::Leave,
        30 if !reset_available()? => Action::Leave,
        30 if started()? => Action::Pause,
        _ => Action::Wait,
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
    let lowered = Lowered::recover(name);
    let shared = shared.and(lowered);
    let saved = match fs::read_to_string(&file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return shared,
        result => result?,
    };
    // Older releases recorded only the interface index.
    let mut fields = saved.split_whitespace();
    let index = fields
        .next()
        .ok_or(io::ErrorKind::InvalidData)?
        .parse()
        .map_err(io::Error::other)?;
    let phy = fields
        .next()
        .map(str::parse)
        .transpose()
        .map_err(io::Error::other)?;
    if fields.next().is_some() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    restore(name, index, phy, Some(&file), true)?;
    shared
}

pub(super) fn same_station(path: &Path, index: u32, phy: Option<u32>) -> io::Result<bool> {
    if !path.join("phy80211").try_exists()? || interface::index(path)? != index {
        return Ok(false);
    }
    match phy {
        Some(phy) => Ok(fs::read_to_string(path.join("phy80211/index"))?
            .trim()
            .parse::<u32>()
            == Ok(phy)),
        None => Ok(true),
    }
}

fn restore(
    name: &str,
    index: u32,
    phy: Option<u32>,
    file: Option<&Path>,
    announce: bool,
) -> io::Result<()> {
    let path = Path::new("/sys/class/net").join(name);
    if same_station(&path, index, phy)? && state(name)? == 10 && same_station(&path, index, phy)? {
        nmcli(&["device", "set", name, "managed", "reset"])?;
        if announce {
            println!("NetworkManager runtime override removed from {name}.");
        }
    }
    if let Some(path) = file {
        fs::remove_file(path)?;
    }
    Ok(())
}

// Only a disconnected, unmanaged station may release its radio slot.
// Remember the exact link we changed. A replacement, a connected link
// or an interface already down at startup must never be raised on exit.
pub(super) struct Lowered<'a> {
    name: &'a str,
    parent: u32,
    phy: u32,
    pending: bool,
}

impl<'a> Lowered<'a> {
    pub fn start(name: &'a str, parent: u32, phy: u32) -> io::Result<Option<Self>> {
        let mut guard = Self {
            name,
            parent,
            phy,
            pending: false,
        };
        if !interface::interface_up(&guard.path())? {
            return Ok(None);
        }
        match guard.idle() {
            // Leave the link up when NetworkManager is restarting.
            Err(e) if e.kind() == io::ErrorKind::NotConnected => return Ok(None),
            Err(e) => return Err(e),
            Ok(false) => return Ok(None),
            Ok(true) => (),
        }
        interface::check_idle_station(parent, phy)?;
        if let Some(file) = marker(name, "lowered") {
            write!(fs::File::create_new(file)?, "{parent} {phy}")?;
        }
        guard.pending = true;
        netlink::set_link(parent, false, None)?;
        if !guard.idle()? || interface::interface_up(&guard.path())? {
            return Err(super::station_changed());
        }
        Ok(Some(guard))
    }

    fn path(&self) -> PathBuf {
        Path::new("/sys/class/net").join(self.name)
    }

    fn idle(&self) -> io::Result<bool> {
        let path = self.path();
        Ok((!network_manager_present() || state(self.name)? == 10)
            && interface::link(&path)? == Link::Disconnected
            && same_station(&path, self.parent, Some(self.phy))?)
    }

    fn recover(name: &str) -> io::Result<()> {
        let Some(file) = marker(name, "lowered") else {
            return Ok(());
        };
        let saved = match fs::read_to_string(file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        let (parent, phy) = saved
            .trim()
            .split_once(' ')
            .ok_or(io::ErrorKind::InvalidData)?;
        let phy = phy.parse().map_err(io::Error::other)?;
        super::roam::wait_for_removal(phy)?;
        let mut guard = Lowered {
            name,
            parent: parent.parse().map_err(io::Error::other)?,
            phy,
            pending: true,
        };
        guard.restore()
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if !std::mem::take(&mut self.pending) {
            return Ok(());
        }
        if !self.idle()? {
            return Err(super::station_changed());
        }
        if !interface::interface_up(&self.path())? {
            interface::check_idle_station(self.parent, self.phy)?;
            netlink::set_link(self.parent, true, None)?;
        }
        if !interface::interface_up(&self.path())? {
            return Err(io::Error::other("could not restore the station up flag"));
        }
        if let Some(file) = marker(self.name, "lowered") {
            fs::remove_file(file)?;
        }
        Ok(())
    }
}

impl Drop for Lowered<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("Station restoration failed. {e}");
        }
    }
}

pub(super) struct Pause<'a> {
    name: &'a str,
    index: u32,
    phy: u32,
    marker: Option<PathBuf>,
    pending: bool,
    announce: bool,
}

impl<'a> Pause<'a> {
    pub fn start(name: &'a str, index: u32, phy: u32) -> io::Result<Self> {
        Self::acquire(name, index, phy, true)
    }

    // The observer owns a time-limited station. Its thread must not wait
    // for a terminal writer or the stdout lock before rejoining the network.
    pub fn for_observer(name: &'a str, index: u32, phy: u32) -> io::Result<Self> {
        Self::acquire(name, index, phy, false)
    }

    fn acquire(name: &'a str, index: u32, phy: u32, announce: bool) -> io::Result<Self> {
        let path = Path::new("/sys/class/net").join(name);
        if state(name)? != 30
            || !same_station(&path, index, Some(phy))?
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
            write!(fs::File::create_new(path)?, "{index} {phy}")?;
        }
        let guard = Self {
            name,
            index,
            phy,
            marker,
            pending: true,
            announce,
        };
        nmcli(&["device", "set", name, "managed", "no"])?;
        if state(name)? != 10 || !same_station(&path, index, Some(phy))? {
            return Err(io::Error::other(
                "NetworkManager did not release the idle station",
            ));
        }
        if announce {
            println!("NetworkManager paused on {name} for this session.");
        }
        Ok(guard)
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.pending) {
            restore(
                self.name,
                self.index,
                Some(self.phy),
                self.marker.as_deref(),
                self.announce,
            )?;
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
    fn retry_reason_distinguishes_read_only_admission_from_session_failure() {
        for (admission, expected) in [
            (None, Retry::LinkChange),
            (
                Some(Admission::Occupied { phy: 1, busy: true }),
                Retry::InterfaceChange,
            ),
            (
                Some(Admission::Channel {
                    phy: 1,
                    mhz: 5200,
                    narrow: false,
                    mask: 0,
                    access: Default::default(),
                }),
                Retry::ChannelChange,
            ),
        ] {
            let error = io::Error::other("radio unavailable");
            assert_eq!(
                failure(&error, admission),
                WifiState::Failed {
                    reason: error.to_string(),
                    retry: expected,
                }
            );
        }
    }

    #[test]
    fn shared_failures_only_suppress_the_same_link() -> io::Result<()> {
        let mut unknown = Sharing::default();
        let occupied = Admission::Occupied { phy: 5, busy: true };
        assert_eq!(
            unknown.failed(
                Path::new("/dev/null"),
                Link::Connected,
                Some(occupied),
                &io::Error::other("busy")
            ),
            WifiState::Failed {
                reason: "busy".into(),
                retry: Retry::LinkChange
            }
        );
        assert!(!unknown.eligible(Link::Connected, || panic!("no baseline"))?);
        let never = || panic!("no link counter needed");
        let failure = failure(&io::Error::other("busy"), None);
        for (link, other) in [
            (Link::Connected, Link::Disconnected),
            (Link::Disconnected, Link::Connected),
        ] {
            let mut sharing = Sharing::default();
            assert!(sharing.eligible(link, never)?);
            sharing = Sharing::Failed(link, Some((3, 34)), None, failure.clone());
            assert!(!sharing.eligible(Link::Blocked, never)?);
            assert!(
                sharing
                    .eligible(link, || Err(io::ErrorKind::NotFound.into()))
                    .is_err()
            );
            assert!(!sharing.eligible(link, || Ok((3, 34)))?);
            assert!(sharing.eligible(link, || Ok((3, 36)))?);
            sharing = Sharing::Failed(link, Some((3, 34)), None, failure.clone());
            assert!(sharing.eligible(link, || Ok((4, 34)))?);
            sharing = Sharing::Failed(link, None, None, failure.clone());
            assert!(!sharing.eligible(link, never)?);
            assert!(sharing.eligible(other, never)?);
            assert!(sharing.eligible(link, never)?);
        }
        Ok(())
    }

    #[test]
    fn admission_rechecks_need_a_stable_change_and_ignore_failed_reads() {
        let channel = |mhz| Admission::Channel {
            phy: 7,
            mhz,
            narrow: false,
            mask: 0,
            access: Default::default(),
        };
        for (failed, changed) in [
            (channel(2437), channel(5180)),
            (
                Admission::Occupied { phy: 7, busy: true },
                Admission::Occupied {
                    phy: 7,
                    busy: false,
                },
            ),
        ] {
            let start = Instant::now();
            let at = |secs| start + Duration::from_secs(secs);
            let mut watch = Recheck {
                failed,
                next: at(1),
                candidate: None,
            };
            assert!(!watch.changed(start, || panic!("too early")));
            assert!(!watch.changed(at(1), || Ok(failed)));
            assert!(!watch.changed(at(4), || Ok(changed)));
            assert!(!watch.changed(at(5), || Ok(failed)));
            assert!(!watch.changed(at(8), || Ok(changed)));
            assert!(!watch.changed(at(9), || Err(io::ErrorKind::NotFound.into())));
            assert!(!watch.changed(at(12), || Ok(changed)));
            assert!(watch.changed(at(13), || Ok(changed)));
        }
        assert!(Admission::from_error(&io::Error::other(super::super::ReceptionStalled)).is_none());
        assert!(Admission::from_error(&io::ErrorKind::PermissionDenied.into()).is_none());
    }

    #[test]
    fn audio_split_waits_for_discovery_but_never_authorizes_a_live_handoff() -> io::Result<()> {
        let watch = StationWatch::new(Handoff::AudioTrial).with_station(Some(149));
        assert_eq!(watch.expected(36, Some(5180))?, Some(5745));
        assert!(!watch.rejoin_when_idle(36, |_| panic!("trial owns timeout")));
        assert!(!watch.allows(36, 149));
        assert!(!watch.allows(36, 36));
        watch.controller(Some(36));
        assert!(
            watch
                .start("unused")
                .as_ref()
                .is_err_and(super::super::is_station_change)
        );
        assert_eq!(watch.station_channel(36), 149);
        Ok(())
    }

    #[test]
    fn separate_start_rejoins_only_when_idle_and_the_station_allows_beacons() -> io::Result<()> {
        let watch = StationWatch::new(Handoff::Separate(vec![1, 6, 11])).with_station(Some(149));
        assert_eq!(watch.phase(), Phase::Sharing);
        assert_eq!(watch.expected(1, Some(2412))?, Some(5745));
        assert!(!watch.allows(1, 149));
        assert!(!watch.rejoin_when_idle(1, |_| false));
        watch.controller(Some(1));
        assert!(!watch.rejoin_when_idle(1, |_| panic!("controller is live")));
        watch.controller(None);
        assert!(!watch.rejoin_when_idle(1, |_| false));
        assert!(watch.rejoin_when_idle(1, |station| station == 149));
        assert!(!watch.rejoin_when_idle(149, |_| panic!("already sharing")));

        let handoff = StationWatch::new(Handoff::Separate(vec![1, 6])).with_station(Some(6));
        handoff.controller(Some(1));
        assert!(!handoff.rejoin_when_idle(1, |_| panic!("controller is live")));
        handoff.controller(None);
        assert!(handoff.rejoin_when_idle(1, |_| panic!("already checked")));
        Ok(())
    }

    #[test]
    fn lost_carrier_allows_one_bounded_retry_on_the_same_station() -> io::Result<()> {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let station = || Ok((23, 95));
        let mut sharing = Sharing::default();
        // A single stale status during an ordinary disconnect is insufficient.
        assert!(!sharing.reconnecting(100, at(0), station));
        assert!(!sharing.reconnecting(30, at(500), station));
        assert!(!sharing.reconnecting(30, at(1500), station));

        let lost = || {
            let mut sharing = Sharing::default();
            assert!(!sharing.reconnecting(100, at(0), station));
            assert!(!sharing.reconnecting(100, at(28_000), station));
            sharing
        };
        let mut sharing = lost();
        for (ms, state) in [(28_100, 120), (28_500, 30), (57_900, 40), (59_999, 30)] {
            assert!(sharing.eligible(Link::Disconnected, station)?);
            assert!(sharing.reconnecting(state, at(ms), station));
        }
        assert!(!sharing.reconnecting(30, at(60_000), station));
        assert!(matches!(sharing, Sharing::Ready));
        for state in [10, 20, 110] {
            let mut sharing = lost();
            assert!(!sharing.reconnecting(state, at(29_000), station));
            assert!(!sharing.reconnecting(30, at(30_000), station));
        }
        for changed in [(24, 95), (23, 97)] {
            let mut sharing = lost();
            assert!(sharing.eligible(Link::Disconnected, || Ok(changed))?);
            assert!(!sharing.reconnecting(30, at(29_000), station));
        }
        for link in [Link::Blocked, Link::Connected] {
            let mut sharing = lost();
            assert_eq!(sharing.eligible(link, station)?, link == Link::Connected);
            assert!(matches!(sharing, Sharing::Ready));
        }
        Ok(())
    }

    #[test]
    fn activation_has_priority_even_before_carrier() -> io::Result<()> {
        let never = || panic!("only a managed idle card needs a startup check");
        for state in [0, 10, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120] {
            assert_eq!(Sharing::select(Link::Blocked, state, never)?, None);
            assert_eq!(
                Sharing::select(Link::Connected, state, never)?,
                matches!(state, 10 | 100).then_some(Mode::Share)
            );
            if state != 30 {
                assert_eq!(
                    Sharing::select(Link::Disconnected, state, never)?,
                    (state == 10).then_some(Mode::Independent)
                );
            }
        }
        assert_eq!(Sharing::select(Link::Disconnected, 30, || Ok(false))?, None);
        assert_eq!(
            Sharing::select(Link::Disconnected, 30, || Ok(true))?,
            Some(Mode::Independent)
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires XAX_TEST_WIFI on a connected NetworkManager station, read-only"]
    fn linux_wifi_activation_priority() -> io::Result<()> {
        let name = std::env::var("XAX_TEST_WIFI").unwrap_or_default();
        if !interface::valid_name(&name) {
            return Err(io::Error::other("set XAX_TEST_WIFI to the station name"));
        }
        let station = Path::new("/sys/class/net").join(&name);
        assert_eq!(
            Sharing::default().next(&station, &name)?,
            Decision::Start(Mode::Share)
        );
        let mhz = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let bus = zbus::Connection::system().await?;
                let service = "org.freedesktop.NetworkManager";
                let manager =
                    Proxy::new(&bus, service, "/org/freedesktop/NetworkManager", service).await?;
                let path: OwnedObjectPath = manager.call("GetDeviceByIpIface", &name).await?;
                let device =
                    Proxy::new(&bus, service, path, "org.freedesktop.NetworkManager.Device")
                        .await?;
                target_frequency(&device).await
            })
            .map_err(io::Error::other)?;
        assert!(mhz.is_some_and(|f| f > 0));
        println!("NetworkManager active AP frequency {mhz:?} MHz");
        // Mimic a stale disconnected plan. Only inspect the D-Bus guard,
        // without opening an AP or changing the running connection.
        match StationWatch::new(Handoff::SameChannel).start(&name) {
            Err(e) if super::super::is_station_change(&e) => Ok(()),
            Err(e) => Err(e),
            Ok(_) => Err(io::Error::other("active station accepted independent use")),
        }
    }

    #[test]
    #[ignore = "requires the private NetworkManager bus and station in tests/wifi-toggle.sh"]
    fn live_controller_reconnect() -> io::Result<()> {
        assert_eq!(std::env::var("XAX_TEST_PRIVATE_NM").as_deref(), Ok("1"));
        let name = "wl-card";
        fs::write("/tmp/startup", "started")?;
        let start = |watch: &StationWatch, idle: u8| -> io::Result<()> {
            fs::write("/tmp/nm-state", idle.to_string())?;
            watch.start(name)?;
            watch.controller(Some(161));
            assert_eq!(watch.phase(), Phase::Idle);
            Ok(())
        };
        let emit =
            |watch: &StationWatch, states: &str, mhz: &str, expected: u8| -> io::Result<()> {
                fs::write("/tmp/frequency", mhz)?;
                fs::write("/tmp/next", states)?;
                fs::rename("/tmp/next", "/tmp/transition")?;
                let deadline = Instant::now() + Duration::from_secs(2);
                while Path::new("/tmp/transition").exists()
                    || watch.state.device.load(Ordering::Acquire) != expected
                {
                    assert!(
                        Instant::now() < deadline,
                        "states {states} on {mhz} remained {:?}",
                        watch.phase()
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(())
            };

        let advance = |watch: &StationWatch, new: u8, mhz: &str, expected: u8| {
            emit(watch, &new.to_string(), mhz, expected)
        };

        // The disconnected scan pause owns exactly one managed -> idle
        // transition. An ordinary activation must still be followed, even
        // after the user manually releases the station while playing.
        {
            let held = StationWatch::new(Handoff::SameChannel);
            start(&held, 30)?;
            held.controller(None);
            held.state.pausing.store(true, Ordering::Release);
            advance(&held, 10, "-", 10)?;
            assert!(!held.state.pausing.load(Ordering::Acquire));
            assert_eq!(held.phase(), Phase::Idle);
            held.controller(Some(161));
            emit(&held, "20 30 40 50 70 100", "5805", 100)?;
            held.resume()?;
            assert_eq!(held.phase(), Phase::Sharing);
        }
        {
            let external = StationWatch::new(Handoff::SameChannel);
            start(&external, 30)?;
            advance(&external, 10, "-", END)?;
        }

        let watch = StationWatch::new(Handoff::SameChannel);
        for idle in [10, 30] {
            start(&watch, idle)?;
            if idle == 10 {
                advance(&watch, 20, "-", 20)?;
                advance(&watch, 30, "-", 30)?;
            }
            advance(&watch, 40, "-", 40)?;
            assert_eq!(watch.phase(), Phase::Connecting);
            assert!(watch.resume().is_err());
            if idle == 10 {
                // Actual MT7922 auto-connect sequence. NetworkManager
                // retrieves stored credentials in under a millisecond.
                emit(&watch, "50 60 40 50 70 80 90 100", "5805", 100)?;
            } else {
                for new in [50, 70, 80, 90, 100] {
                    advance(&watch, new, "5805", new)?;
                }
            }
            assert_eq!(watch.phase(), Phase::Activated);
            watch.resume()?;
            assert_eq!(watch.phase(), Phase::Sharing);
        }

        // A network picker can nominate a different band before the
        // supplicant associates on the controller's channel. Include the
        // saved-credential detour seen on the MT7922.
        for candidate in ["2437", "6135", "-"] {
            start(&watch, 30)?;
            emit(&watch, "40 50 60 40 50", candidate, 50)?;
            assert_eq!(watch.phase(), Phase::Connecting);
            assert!(watch.resume().is_err());
            emit(&watch, "70 80 90 100", "5805", 100)?;
            watch.resume()?;
            assert_eq!(watch.live_channel(), Some(161));
        }

        // No state signal during a slow association. Read the current
        // selection at the deadline, then still verify the final AP.
        start(&watch, 30)?;
        emit(&watch, "40 50", "2437", 50)?;
        fs::write("/tmp/frequency", "5805")?;
        thread::sleep(Duration::from_millis(1250));
        assert_eq!(watch.phase(), Phase::Connecting);
        advance(&watch, 100, "5805", 100)?;
        watch.resume()?;

        // Intel AX1650s after leaving dedicated mode. The controller GO
        // stays on 36 through a slow association on 6, with or without
        // a subsequent same-network preference for 5 GHz.
        let dual = Arc::new(StationWatch::new(Handoff::Separate(vec![6, 36, 161])));
        for wifi in [6, 161] {
            start(&dual, 30)?;
            dual.controller(None);
            super::super::tests::with_live_controllers(dual.clone(), || {
                assert_eq!(dual.station_channel(36), 36);
                emit(&dual, "40 50 60 40 50", "2437", 50)?;
                thread::sleep(Duration::from_millis(1250));
                assert_eq!(dual.phase(), Phase::Connecting);
                assert_eq!(dual.station_channel(36), 6);
                assert_eq!(dual.expected(36, None)?, None);
                assert_eq!(dual.expected(36, Some(2437))?, Some(2437));
                assert!(dual.expected(36, Some(6135)).is_err());
                assert!(dual.moved(161).is_err());
                emit(&dual, "70 80 90 100", "2437", 100)?;
                assert_eq!(dual.expected(36, Some(5180))?, Some(2437));
                assert!(dual.moved(44).is_err());
                if wifi == 161 {
                    dual.moved(wifi)?;
                }
                dual.resume()
            })?;
            assert_eq!(dual.live_channel(), Some(36));
            assert_eq!(dual.expected(36, None)?, Some(interface::frequency(wifi)));
        }
        for mhz in ["-", "5220", "6135"] {
            let dual = StationWatch::new(Handoff::Separate(vec![6, 36, 161]));
            start(&dual, 30)?;
            emit(&dual, "40 50 70", mhz, END)?;
        }

        // Never constrain association to this channel. Unknown targets,
        // incompatible bands and a late change of candidate all release it.
        for mhz in ["-", "0", "5180", "6135"] {
            let watch = StationWatch::new(Handoff::SameChannel);
            start(&watch, 30)?;
            advance(&watch, 40, "-", 40)?;
            advance(&watch, 50, mhz, END)?;
            assert!(watch.check().is_err());
        }
        for (new, mhz) in [(70, "5180"), (70, "-"), (100, "6135"), (120, "5805")] {
            let watch = StationWatch::new(Handoff::SameChannel);
            start(&watch, 30)?;
            advance(&watch, 40, "5805", 40)?;
            advance(&watch, 50, "5805", 50)?;
            advance(&watch, new, mhz, END)?;
        }
        for (states, mhz) in [("40 50", "5180"), ("40 50 60", "5805"), ("120", "5805")] {
            let watch = StationWatch::new(Handoff::SameChannel);
            start(&watch, 30)?;
            emit(&watch, "40 50 60", "5805", 60)?;
            assert_eq!(watch.phase(), Phase::Connecting);
            emit(&watch, states, mhz, END)?;
        }
        // A credential prompt with no response must release promptly.
        let waiting = StationWatch::new(Handoff::SameChannel);
        start(&waiting, 30)?;
        emit(&waiting, "40 50 60", "5805", END)?;
        drop(waiting);
        start(&watch, 30)?;
        advance(&watch, 40, "5805", 40)?;
        advance(&watch, 50, "5805", 50)?;
        watch.controller(None);
        assert!(watch.check().is_err());
        drop(watch);

        let single = StationWatch::new(Handoff::Release);
        start(&single, 30)?;
        advance(&single, 40, "5805", END)?;
        assert!(!Path::new("/tmp/nm-changes").exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires the private NetworkManager bus and station in tests/wifi-toggle.sh"]
    fn shared_auto_connect() -> io::Result<()> {
        assert_eq!(
            std::env::var_os("XAX_TEST_PRIVATE_NM").as_deref(),
            Some(std::ffi::OsStr::new("1"))
        );
        let name = "wl-card";
        let station = Path::new("/sys/class/net/wl-card");
        let mut sharing = Sharing::default();
        let next = |carrier: &str, state: &str, sharing: &mut Sharing| {
            fs::write(station.join("carrier"), carrier)?;
            fs::write("/tmp/nm-state", state)?;
            sharing.next(station, name)
        };
        assert_eq!(
            next("0", "30", &mut sharing)?,
            Decision::Wait(WifiState::WaitingForNetwork)
        );
        assert_eq!(dedicated(name, Link::Disconnected)?, Action::Wait);
        fs::write("/tmp/startup", "started")?;
        assert_eq!(
            next("0", "30", &mut sharing)?,
            Decision::Start(Mode::Independent)
        );
        assert_eq!(dedicated(name, Link::Disconnected)?, Action::Pause);
        assert_eq!(dedicated(name, Link::Connected)?, Action::Wait);
        let watch = StationWatch::new(Handoff::SameChannel);
        watch.start(name)?;
        let yield_on = |watch: &StationWatch, event: &str| -> io::Result<()> {
            watch.check()?;
            fs::write(event, "")?;
            let limit = Instant::now() + Duration::from_secs(2);
            while watch.phase() != Phase::End && Instant::now() < limit {
                thread::sleep(Duration::from_millis(5));
            }
            assert!(watch.check().is_err());
            Ok(())
        };
        yield_on(&watch, "/tmp/activate")?;
        assert_eq!(interface::link(station)?, Link::Disconnected);
        assert_eq!(
            sharing.next(station, name)?,
            Decision::Wait(WifiState::WaitingForNetwork)
        );
        assert!(StationWatch::new(Handoff::SameChannel).start(name).is_err());
        drop(watch);
        // An unsuccessful activation can return to idle without carrier.
        assert_eq!(
            next("0", "30", &mut sharing)?,
            Decision::Start(Mode::Independent)
        );
        StationWatch::new(Handoff::SameChannel).start(name)?;
        assert_eq!(
            next("1", "70", &mut sharing)?,
            Decision::Wait(WifiState::WaitingForNetwork)
        );
        assert_eq!(
            next("1", "100", &mut sharing)?,
            Decision::Start(Mode::Share)
        );
        // Rebuild during a live link loss. The restarted watcher first
        // sees a disconnected kernel station and an active NM connection.
        let mut restarted = Sharing::default();
        fs::write(station.join("carrier_changes"), "7")?;
        let start = Instant::now();
        for (ms, carrier, state, expected) in [
            (0, "0", "100", Decision::Wait(WifiState::WaitingForNetwork)),
            (
                27_500,
                "0",
                "100",
                Decision::Wait(WifiState::WaitingForNetwork),
            ),
            (28_000, "0", "30", Decision::Wait(WifiState::Recovering)),
            (57_900, "0", "40", Decision::Wait(WifiState::Recovering)),
            (
                58_200,
                "1",
                "70",
                Decision::Wait(WifiState::WaitingForNetwork),
            ),
            (58_500, "1", "100", Decision::Start(Mode::Share)),
        ] {
            fs::write(station.join("carrier"), carrier)?;
            fs::write("/tmp/nm-state", state)?;
            assert_eq!(
                restarted.next_at(station, name, start + Duration::from_millis(ms))?,
                expected
            );
        }
        // A sibling can release the last slot without a single change to
        // this station's carrier, index or NetworkManager activation.
        fs::write(station.join("carrier_changes"), "9")?;
        let sibling = station.join("phy80211/device/net/wl-other");
        fs::create_dir_all(sibling.join("phy80211"))?;
        fs::write(sibling.join("phy80211/index"), "5")?;
        fs::write(sibling.join("operstate"), "up")?;
        let occupied = Some(Admission::Occupied { phy: 5, busy: true });
        let reason = sharing.failed(
            station,
            Link::Connected,
            occupied,
            &io::Error::other("occupied"),
        );
        let check = |sharing: &mut Sharing| {
            let Sharing::Failed(_, _, Some(recheck), _) = sharing else {
                panic!("standby cleared without a stable change")
            };
            recheck.next = Instant::now();
            sharing.next(station, name)
        };
        assert_eq!(check(&mut sharing)?, Decision::Wait(reason.clone()));
        fs::write(sibling.join("operstate"), "down")?;
        assert_eq!(check(&mut sharing)?, Decision::Wait(reason.clone()));
        fs::write(sibling.join("operstate"), "up")?;
        assert_eq!(check(&mut sharing)?, Decision::Wait(reason.clone()));
        fs::write(sibling.join("operstate"), "down")?;
        assert_eq!(check(&mut sharing)?, Decision::Wait(reason.clone()));
        assert_eq!(check(&mut sharing)?, Decision::Start(Mode::Share));
        assert_eq!(interface::connection(station)?, (23, 9));
        let reason = sharing.failed(
            station,
            Link::Connected,
            None,
            &io::Error::other("unavailable"),
        );
        assert_eq!(sharing.next(station, name)?, Decision::Wait(reason));
        assert_eq!(
            next("0", "110", &mut sharing)?,
            Decision::Wait(WifiState::WaitingForNetwork)
        );
        assert_eq!(
            next("0", "30", &mut sharing)?,
            Decision::Start(Mode::Independent)
        );
        let watch = StationWatch::new(Handoff::SameChannel);
        watch.start(name)?;
        yield_on(&watch, "/tmp/stop-manager")?;
        assert_eq!(
            next("0", "10", &mut sharing)?,
            Decision::Start(Mode::Independent)
        );
        assert_eq!(dedicated(name, Link::Disconnected)?, Action::Leave);
        StationWatch::new(Handoff::SameChannel).start(name)?;
        assert!(!Path::new("/tmp/nm-changes").exists());
        Ok(())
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
