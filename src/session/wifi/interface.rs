//! Use a separate AP for hardware ACKs and timed beacons, and a passive
//! monitor alongside it for Xbox management subtypes and QoS frames.
//! The original managed interface is only queried unless --pause-nm is explicit.
mod health;
#[cfg(all(test, xax_wake_lab))]
mod wake_lab;

use super::netlink::{self, Attributes, Nl80211, attributes, get, number};
use crate::session::ReconnectChannel;
use crate::wire::{self, Mac};
use std::{
    fs, io,
    path::Path,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const GET_WIPHY: u8 = 1;
const GET_INTERFACE: u8 = 5;
const SET_INTERFACE: u8 = 6;
const NEW_INTERFACE: u8 = 7;
const SET_BEACON: u8 = 14;
const START_AP: u8 = 15;
const STOP_AP: u8 = 16;
const SET_BSS: u8 = 25;

// Stable values from linux/nl80211.h.
const WIPHY: u16 = 1;
const IFINDEX: u16 = 3;
const IFNAME: u16 = 4;
const IFTYPE: u16 = 5;
const MAC: u16 = 6;
const BEACON_INTERVAL: u16 = 12;
const DTIM_PERIOD: u16 = 13;
const BEACON_HEAD: u16 = 14;
const BANDS: u16 = 22;
const MONITOR_FLAGS: u16 = 23;
const SUPPORTED: u16 = 32;
const BASIC_RATES: u16 = 36;
const FREQ: u16 = 38;
const FRAME_DATA: u16 = 51;
const SSID: u16 = 52;
const PRIVACY: u16 = 70;
const WOWLAN_TRIGGERS_SUPPORTED: u16 = 118;
const COMBINATIONS: u16 = 120;
const SOFTWARE: u16 = 121;
const HIDDEN_SSID: u16 = 126;
const TX_NO_CCK_RATE: u16 = 135;
const WIDTH: u16 = 159;
const SPLIT_WIPHY_DUMP: u16 = 174;
const SOCKET_OWNER: u16 = 204;

const STATION: u32 = 2;
const AP: u32 = 3;
const MONITOR: u32 = 6;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Mode {
    Dedicated(u8),
    Receiver { ifindex: u32, resume: Option<u8> },
    Share,
}

// Try both bands early instead of crossing nine 5 GHz channels before
// advertising on 2.4 GHz. The kernel still filters every channel.
const CHANNELS: [u8; 12] = [36, 1, 40, 6, 44, 11, 48, 149, 153, 157, 161, 165];

fn frequency(channel: u8) -> u32 {
    let base = if channel <= 11 { 2407 } else { 5000 };
    base + 5 * u32::from(channel)
}

fn allowed(phy: &[u8], channel: u8) -> bool {
    attributes(phy)
        .filter(|&(kind, _)| kind == BANDS)
        .flat_map(|(_, bands)| attributes(bands))
        .any(|(_, band)| {
            // NL80211_BAND_ATTR_FREQS, then FREQUENCY_ATTR_FREQ / DISABLED / NO_IR / RADAR / NO_20MHZ
            attributes(get(band, 1).unwrap_or_default()).any(|(_, entry)| {
                number(entry, 1) == Some(frequency(channel))
                    && [2, 3, 5, 16].iter().all(|&flag| get(entry, flag).is_none())
            })
        })
}

// Drivers can put AP and station in one combined limit or separate
// limits. Software interface types do not consume hardware slots.
fn sharing_supported(phy: &[u8]) -> bool {
    let software = get(phy, SOFTWARE).unwrap_or_default();
    let required = [STATION, AP, MONITOR].map(|t| t as u16);
    let hardware = required.into_iter().filter(|&t| get(software, t).is_none());
    let count = hardware.clone().count() as u32;
    attributes(get(phy, COMBINATIONS).unwrap_or_default()).any(|(_, combo)| {
        // NL80211_IFACE_COMB_MAXNUM and NUM_CHANNELS
        if number(combo, 2).unwrap_or(0) < count || number(combo, 4).unwrap_or(0) == 0 {
            return false;
        }
        let mut covered = [false; 3];
        for (_, limit) in attributes(get(combo, 1).unwrap_or_default()) {
            // NL80211_IFACE_LIMIT_TYPES and MAX
            let types = get(limit, 2).unwrap_or_default();
            let used = hardware
                .clone()
                .filter(|&t| get(types, t).is_some())
                .count() as u32;
            if used > number(limit, 1).unwrap_or(0) {
                return false;
            }
            for (i, t) in required.iter().enumerate() {
                covered[i] |= get(types, *t).is_some();
            }
        }
        required
            .into_iter()
            .enumerate()
            .all(|(i, t)| covered[i] || get(software, t).is_some())
    })
}

fn check_channel(mode: Mode, current: Option<u32>, available: &[u8]) -> io::Result<u8> {
    match (mode, current) {
        (Mode::Receiver { resume, .. }, None) => available
            .iter()
            .copied()
            .min_by_key(|&ch| (Some(ch) != resume, ch < 36, ch))
            .ok_or_else(|| io::Error::other("no permitted Xbox channel on this adapter")),
        (Mode::Receiver { .. }, Some(_)) => Err(io::Error::other(
            "Xbox adapter is being used for Wi-Fi. Leave the station disconnected",
        )),
        (Mode::Dedicated(ch), None) if CHANNELS.contains(&ch) => Ok(ch),
        (Mode::Dedicated(_), None) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported Xbox wireless channel",
        )),
        (Mode::Dedicated(_), Some(_)) => Err(io::Error::other(
            "Wi-Fi is already in use. Use --share on a compatible channel or choose an idle radio",
        )),
        (Mode::Share, None) => Err(io::Error::other("--share needs an active Wi-Fi connection")),
        (Mode::Share, Some(mhz @ 5925..=7125)) => Err(io::Error::other(format!(
            "cannot share {mhz} MHz. Xbox Wireless needs a compatible 2.4 or 5 GHz channel. The 6 GHz connection was left unchanged"
        ))),
        (Mode::Share, Some(mhz)) => CHANNELS
            .into_iter()
            .find(|&ch| frequency(ch) == mhz)
            .ok_or_else(|| {
                io::Error::other(format!(
                    "cannot share {mhz} MHz with Xbox Wireless. No channel change requested"
                ))
            }),
    }
}

fn receiver_address(permanent: &str) -> io::Result<Mac> {
    let mut parts = permanent.split(':');
    let mut factory = [0; 6];
    for byte in &mut factory {
        let part = parts
            .next()
            .filter(|s| s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(invalid)?;
        *byte = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
    }
    if parts.next().is_some() || factory == [0; 6] || factory[0] & 1 != 0 {
        return Err(invalid());
    }
    Ok(crate::usb::xbox_address(factory))
}

fn check_address(mode: Mode, station: &[u8], mac: Mac, path: &Path) -> io::Result<()> {
    if get(station, MAC) != Some(&mac) {
        return Ok(());
    }
    // The original receiver can already expose its Xbox BSSID as the
    // factory address. mac80211 only permits sharing it with a down station.
    if matches!(mode, Mode::Receiver { .. }) {
        let flags = fs::read_to_string(path.join("flags"))?;
        let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
            .map_err(|_| invalid())?;
        if flags & nix::libc::IFF_UP as u32 == 0 {
            return Ok(());
        }
    }
    Err(io::Error::other(
        "Wi-Fi address conflict. The Xbox adapter's station must be down",
    ))
}

pub(super) fn valid_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && !name.starts_with('-')
        && name.len() < nix::libc::IFNAMSIZ
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "missing or invalid Wi-Fi interface information",
    )
}

fn query(nl: &Nl80211, index: u32) -> io::Result<Vec<u8>> {
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, index);
    let data = nl.query(GET_INTERFACE, &attrs)?;
    if number(&data, IFINDEX) != Some(index) {
        return Err(invalid());
    }
    Ok(data)
}

fn hardware(nl: &Nl80211, phy: u32) -> io::Result<Vec<u8>> {
    let mut attrs = Attributes::default();
    attrs.number(WIPHY, phy);
    attrs.put(SPLIT_WIPHY_DUMP, &[]);
    let data = nl.dump(GET_WIPHY, &attrs)?;
    if number(&data, WIPHY) != Some(phy)
        || attributes(&data).any(|(key, value)| key == WIPHY && value != phy.to_ne_bytes())
    {
        return Err(invalid());
    }
    Ok(data)
}

// WoWLAN packet patterns match decapsulated data, not the management
// frames sent by a disconnected controller. "Any" is not Xbox-specific.
fn wake_support(data: &[u8]) -> &'static str {
    if get(data, WOWLAN_TRIGGERS_SUPPORTED).is_some_and(|v| attributes(v).next().is_some()) {
        "available (no Xbox trigger)"
    } else {
        "unsupported"
    }
}

pub(crate) fn receiver_wake(ifindex: u32) -> io::Result<&'static str> {
    let nl = Nl80211::open()?;
    let phy = number(&query(&nl, ifindex)?, WIPHY).ok_or_else(invalid)?;
    Ok(wake_support(&hardware(&nl, phy)?))
}

pub(super) fn index(path: &Path) -> io::Result<u32> {
    fs::read_to_string(path.join("ifindex"))?
        .trim()
        .parse()
        .map_err(|_| invalid())
}

fn carrier(path: &Path) -> io::Result<bool> {
    // Linux returns EINVAL when reading carrier on a closed interface.
    let connected = match fs::read_to_string(path.join("carrier")) {
        Err(e)
            if e.raw_os_error() == Some(nix::libc::EINVAL)
                && fs::read_to_string(path.join("operstate"))?.trim() == "down" =>
        {
            return Ok(false);
        }
        other => other?,
    };
    match connected.trim() {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(invalid()),
    }
}

// Only the explicit supplement checks this. Never bring down the station
// or clear a radio block to make room for controllers.
pub(super) fn idle(path: &Path) -> io::Result<bool> {
    if carrier(path)? {
        return Ok(false);
    }
    for entry in fs::read_dir(path.join("phy80211"))? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b"rfkill")
            && (fs::read_to_string(entry.path().join("soft"))?.trim() != "0"
                || fs::read_to_string(entry.path().join("hard"))?.trim() != "0")
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn active_frequency(data: &[u8], path: &Path) -> io::Result<Option<u32>> {
    if number(data, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("select a managed Wi-Fi interface"));
    }
    let connected = carrier(path)?;
    let mhz = number(data, FREQ);
    if connected && mhz.is_none() {
        return Err(io::Error::other(
            "cannot determine connected Wi-Fi frequency",
        ));
    }
    if !connected && mhz.is_some() {
        return Err(io::Error::other(
            "Wi-Fi channel is changing. Retry after the connection settles",
        ));
    }
    Ok(mhz)
}

// A desktop network manager can turn a freshly created AP back into a
// scanning station and randomize its MAC. Only yield the temporary AP to
// Xax, by its verified name and ifindex, with no persistent NM setting.
fn claim_ap(name: &str, idx: u32) -> io::Result<()> {
    if !Path::new("/run/NetworkManager/devices").is_dir() {
        return Ok(());
    }
    let path = Path::new("/sys/class/net").join(name);
    let mut attempts = 20;
    loop {
        attempts -= 1;
        if index(&path)? != idx {
            return Err(invalid());
        }
        let output = Command::new("/usr/bin/nmcli")
            .args(["--wait", "2", "device", "set", name, "managed", "no"])
            .output()
            .map_err(|e| io::Error::new(e.kind(), format!("need nmcli to reserve {name}: {e}")))?;
        match output.status.code() {
            Some(0) => return netlink::set_link(idx, false, None),
            Some(8) => return Ok(()), // NetworkManager is not running
            Some(10) if attempts > 0 => thread::sleep(Duration::from_millis(25)), // not discovered yet
            _ => {
                return Err(io::Error::other(format!(
                    "cannot reserve {name}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
    }
}

// Validate the explicit interface even while waiting for a dongle. Never
// start a second session on an Xbox station passed as the computer card.
pub(super) fn computer(name: &str, mode: Mode) -> io::Result<()> {
    if let Mode::Dedicated(_) = mode {
        check_channel(mode, None, &CHANNELS)?;
    }
    let radio = Path::new("/sys/class/net").join(name).join("phy80211");
    let device = radio
        .join("device")
        .canonicalize()
        .map_err(|_| io::Error::other(format!("{name} has no Wi-Fi radio")))?;
    if let Some(parent) = device.parent()
        && parent.join("idVendor").try_exists()?
        && crate::usb::adapter_at(parent)?.is_some()
    {
        return Err(io::Error::other(
            "select a computer Wi-Fi card, use xax run for Xbox adapters",
        ));
    }
    Ok(())
}

// A computer card must never retune a user's network. The receiver starts
// and finishes on its preferred channel and sweeps only permitted channels.
fn scan_order(mode: Mode, channel: u8, mut available: Vec<u8>) -> Vec<u8> {
    if matches!(mode, Mode::Receiver { .. }) {
        prefer_channel(&mut available, channel);
        available
    } else {
        vec![channel]
    }
}

fn prefer_channel(scan: &mut [u8], channel: u8) {
    if let Some(index) = scan.iter().position(|&c| c == channel) {
        scan[..=index].rotate_right(1);
    }
}

impl Mode {
    // Inspection already put any permitted resume channel first. A saved
    // hint cannot displace it or add a channel to the approved list.
    pub fn prefer_saved(self, scan: &mut [u8], saved: Option<u8>) -> ReconnectChannel {
        if let Self::Receiver { resume, .. } = self {
            if resume == Some(scan[0]) {
                return ReconnectChannel::Confirmed;
            }
            if let Some(ch) = saved {
                prefer_channel(scan, ch);
                if scan[0] == ch {
                    return ReconnectChannel::Confirmed;
                }
            }
        }
        ReconnectChannel::Candidate
    }
}

pub(super) struct Plan {
    nl: Nl80211,
    phy: u32,
    parent: u32,
    pub mac: Mac,
    pub scan: Vec<u8>,
    pub mode: Mode,
}

impl Plan {
    pub fn inspect(name: &str, mode: Mode) -> io::Result<Self> {
        let receiver = matches!(mode, Mode::Receiver { .. });
        if !receiver {
            computer(name, mode)?;
        }
        let path = Path::new("/sys/class/net").join(name);
        let parent =
            index(&path).map_err(|e| io::Error::new(e.kind(), format!("interface {name}: {e}")))?;
        let radio = path.join("phy80211");
        let phy = fs::read_to_string(radio.join("index"))
            .map_err(|_| io::Error::other(format!("{name} has no Wi-Fi radio")))?
            .trim()
            .parse()
            .map_err(|_| invalid())?;
        let driver = fs::read_link(radio.join("device/driver"))?;
        if let Mode::Receiver { ifindex, .. } = mode
            && (parent != ifindex || !driver.ends_with("mt76x2u"))
        {
            return Err(io::Error::other(
                "Xbox adapter interface changed during discovery",
            ));
        }
        let nl = Nl80211::open()
            .map_err(|e| io::Error::new(e.kind(), format!("nl80211 unavailable: {e}")))?;
        let station = query(&nl, parent)?;
        if number(&station, WIPHY) != Some(phy) {
            return Err(invalid());
        }
        let current = active_frequency(&station, &path)?;
        let hardware = hardware(&nl, phy)?;
        let supported = get(&hardware, SUPPORTED).ok_or_else(invalid)?;
        let software = get(&hardware, SOFTWARE).unwrap_or_default();
        let ap = get(supported, AP as u16).is_some();
        let monitor =
            get(supported, MONITOR as u16).is_some() || get(software, MONITOR as u16).is_some();
        let mut channels: Vec<_> = CHANNELS
            .into_iter()
            .filter(|&c| allowed(&hardware, c))
            .collect();
        if !receiver {
            channels.sort_unstable();
        }
        let sharing = sharing_supported(&hardware);
        if !receiver || cfg!(xax_wake_lab) {
            println!(
                "{name} · phy{phy} · {}",
                driver.file_name().unwrap_or_default().to_string_lossy()
            );
            println!(
                "AP {ap} · monitor {monitor} · concurrent station {sharing} · available Xbox channels {channels:?}"
            );
        }
        if !ap || !monitor {
            return Err(io::Error::other(
                "both AP and monitor interfaces are required",
            ));
        }
        let channel = check_channel(mode, current, &channels)?;
        if mode == Mode::Share && !sharing {
            return Err(io::Error::other(
                "radio does not advertise AP and monitor alongside a station",
            ));
        }
        if !channels.contains(&channel) {
            return Err(io::Error::other(format!(
                "channel {channel} unavailable for initiating Xbox Wireless on this radio"
            )));
        }
        // Check only siblings on the selected hardware. A receiver session
        // has no reason to enumerate the computer's other network devices.
        for other in fs::read_dir(radio.join("device/net"))? {
            let p = other?.path();
            if p.file_name() != path.file_name()
                && fs::read_to_string(p.join("phy80211/index"))
                    .is_ok_and(|v| v.trim().parse::<u32>() == Ok(phy))
                && fs::read_to_string(p.join("operstate"))?.trim() != "down"
            {
                return Err(io::Error::other(
                    "another interface is active on this radio",
                ));
            }
        }
        // Stable per physical radio even if the desktop randomizes the station address.
        let permanent = fs::read_to_string(radio.join("macaddress"))?;
        let mac = if matches!(mode, Mode::Receiver { .. }) {
            receiver_address(permanent.trim())?
        } else {
            let digest = openssl::sha::sha256(permanent.trim().as_bytes());
            [0x62, 0x45, 0xbd, digest[0], digest[1], digest[2]]
        };
        check_address(mode, &station, mac, &path)?;
        Ok(Self {
            nl,
            phy,
            parent,
            mac,
            scan: scan_order(mode, channel, channels),
            mode,
        })
    }

    pub fn use_saved(&mut self, mac: Mac) -> io::Result<()> {
        if get(&query(&self.nl, self.parent)?, MAC) == Some(&mac) {
            return Err(io::Error::other("Wi-Fi address conflict"));
        }
        self.mac = mac;
        Ok(())
    }

    fn create(&self, role: u32, name: &str, mac: Option<&Mac>) -> io::Result<u32> {
        let mut attrs = Attributes::default();
        attrs.number(WIPHY, self.phy);
        attrs.number(IFTYPE, role);
        attrs.put(IFNAME, format!("{name}\0").as_bytes());
        // Closing this socket also removes both interfaces on errors and SIGKILL.
        attrs.put(SOCKET_OWNER, &[]);
        if role == MONITOR {
            // mac80211 defaults to OTHER_BSS and CONTROL. Keep the physical
            // radio's BSSID filtering enabled and leave ACKs to the AP.
            attrs.put(MONITOR_FLAGS, &[]);
        }
        if let Some(mac) = mac {
            attrs.put(MAC, mac);
        }
        let reply = self.nl.query(NEW_INTERFACE, &attrs)?;
        let idx = number(&reply, IFINDEX).ok_or_else(invalid)?;
        if idx == 0
            || idx == self.parent
            || number(&reply, WIPHY) != Some(self.phy)
            || number(&reply, IFTYPE) != Some(role)
        {
            return Err(invalid());
        }
        // The Xbox-only udev rule keeps every interface on the USB radio
        // unmanaged. A dongle session must never run nmcli.
        if role == AP && !matches!(self.mode, Mode::Receiver { .. }) {
            claim_ap(name, idx)?;
            if number(&query(&self.nl, idx)?, IFTYPE) != Some(AP) {
                let mut attrs = Attributes::default();
                attrs.number(IFINDEX, idx);
                attrs.number(IFTYPE, AP);
                self.nl.apply(SET_INTERFACE, &attrs)?;
            }
        }
        let info = query(&self.nl, idx)?;
        let change = mac.filter(|addr| get(&info, MAC) != Some(addr.as_slice()));
        netlink::set_link(idx, true, change)?;
        let info = query(&self.nl, idx)?;
        if number(&info, IFTYPE) != Some(role)
            || mac.is_some_and(|addr| get(&info, MAC) != Some(addr))
        {
            return Err(io::Error::other(
                "driver did not accept the controller interface address",
            ));
        }
        Ok(idx)
    }

    pub fn start(self) -> io::Result<Interfaces> {
        let ap = self
            .create(AP, &format!("xax{}ap", self.phy), Some(&self.mac))
            .map_err(|e| io::Error::other(format!("cannot add temporary Xbox AP: {e}")))?;
        let monitor_name = format!("xax{}rx", self.phy);
        let monitor = self
            .create(MONITOR, &monitor_name, None)
            .map_err(|e| io::Error::other(format!("cannot add companion monitor: {e}")))?;
        let channels = Channels {
            parent: self.parent,
            shared_monitor: (self.mode == Mode::Share).then_some(monitor_name),
            ap,
            mac: self.mac,
            channel: Arc::new(Mutex::new(self.scan[0])),
        };
        channels.check_parent(&self.nl, self.scan[0])?;
        let interfaces = Interfaces {
            nl: self.nl,
            channels,
            monitor,
        };
        interfaces.start_ap(self.scan[0], false)?;
        interfaces.check()?;
        Ok(interfaces)
    }
}

pub(super) struct Interfaces {
    nl: Nl80211,
    pub channels: Channels,
    pub monitor: u32,
}

#[derive(Clone)]
pub(super) struct Channels {
    parent: u32,
    // Only shared sessions watch for loss of reception on both interfaces.
    shared_monitor: Option<String>,
    ap: u32,
    mac: Mac,
    // Serialize AP restarts with the off-thread health check only.
    channel: Arc<Mutex<u8>>,
}

impl Channels {
    fn check_parent(&self, nl: &Nl80211, channel: u8) -> io::Result<()> {
        let parent = query(nl, self.parent)?;
        let expected = self.shared_monitor.as_ref().map(|_| frequency(channel));
        if number(&parent, IFTYPE) != Some(STATION) || number(&parent, FREQ) != expected {
            return Err(io::Error::other(
                "Wi-Fi connection changed. Stopping Xbox Wi-Fi instead of retuning the network",
            ));
        }
        Ok(())
    }

    fn check(&self, nl: &Nl80211) -> io::Result<()> {
        let channel = self.channel.lock().unwrap();
        self.check_parent(nl, *channel)?;
        let info = query(nl, self.ap)?;
        let mhz = number(&info, FREQ);
        let role = number(&info, IFTYPE);
        let same_address = get(&info, MAC) == Some(&self.mac);
        if mhz != Some(frequency(*channel)) || role != Some(AP) || !same_address {
            return Err(io::Error::other(format!(
                "temporary Xbox AP changed or stopped (frequency {mhz:?}, type {role:?}, address unchanged {same_address})"
            )));
        }
        Ok(())
    }

    // A slow network driver must never block input delivery while we check
    // for roaming or interface changes. A separate netlink socket is read-only.
    pub fn guard(
        self,
        mut role: super::Role<'_>,
        saved: Option<super::saved::Channel>,
        run: impl FnOnce(&Guard) -> io::Result<()>,
    ) -> io::Result<()> {
        let guard = Guard {
            confirmed_channel: saved.as_ref().map(|_| AtomicU8::new(0)),
            ..Guard::default()
        };
        let nl = Nl80211::open()?;
        thread::scope(|scope| {
            let (done, rx) = mpsc::channel::<()>();
            let guard = &guard;
            let watcher = scope.spawn(move || {
                let result = self.watch(&nl, &mut role, &rx, guard, saved);
                guard.end.store(true, Ordering::Relaxed);
                result
            });
            let result = run(guard);
            drop(done);
            watcher.join().unwrap().and(result)
        })
    }

    fn watch(
        &self,
        nl: &Nl80211,
        role: &mut super::Role<'_>,
        rx: &mpsc::Receiver<()>,
        guard: &Guard,
        saved: Option<super::saved::Channel>,
    ) -> io::Result<()> {
        use super::Role;
        let mut channel = saved.zip(guard.confirmed_channel.as_ref());
        let mut health = self.shared_monitor.as_deref().and_then(health::Watch::new);
        let mut check_at = Instant::now() + Duration::from_secs(1);
        loop {
            let interval = match role {
                Role::Receiver(Some(_), _) => Duration::from_millis(40),
                Role::Supplement => Duration::from_millis(250),
                Role::Receiver(None, _) | Role::Fixed => Duration::from_secs(1),
            };
            let event = rx.recv_timeout(interval);
            if let Some((hint, confirmed)) = &mut channel {
                hint.remember(confirmed.load(Ordering::Relaxed));
            }
            if !matches!(event, Err(mpsc::RecvTimeoutError::Timeout)) {
                return Ok(());
            }
            match role {
                Role::Receiver(Some(controls), _) => {
                    if controls.poll()? {
                        guard.button.store(true, Ordering::Relaxed);
                    }
                }
                Role::Supplement if crate::watch::dongle_present(&crate::usb::adapters()?) => {
                    println!("Xbox receiver connected. Releasing the computer Wi-Fi card.");
                    return Ok(());
                }
                _ => {}
            }
            if Instant::now() < check_at {
                continue;
            }
            self.check(nl)?;
            if let Some(watch) = &mut health
                && watch.stalled(
                    self.parent,
                    guard.controller_timeout.swap(false, Ordering::Relaxed),
                )
            {
                return Err(io::Error::other(
                    "Shared Wi-Fi stopped receiving on both the station and controller monitor. Stopping Xbox Wi-Fi. Check Wi-Fi connectivity before retrying",
                ));
            }
            check_at = Instant::now() + Duration::from_secs(1);
        }
    }
}

#[derive(Default)]
pub(super) struct Guard {
    pub end: AtomicBool,
    pub button: AtomicBool,
    pub controller_timeout: AtomicBool,
    pub confirmed_channel: Option<AtomicU8>,
}

impl Interfaces {
    pub fn pause_nm<'a>(&self, name: &'a str) -> io::Result<super::nm::Pause<'a>> {
        if self.channels.shared_monitor.is_some() {
            return Err(io::Error::other("Cannot pause a shared station"));
        }
        self.check()?;
        super::nm::Pause::start(name, self.channels.parent)
    }

    pub fn check(&self) -> io::Result<()> {
        self.channels.check(&self.nl)
    }

    // Management replies belong to the AP. Use its normal transmit path
    // with hardware retries on the current channel. A returned cookie means
    // submission only. mac80211 reports actual TX status on the monitor.
    pub fn management(&self, frame: &[u8]) -> io::Result<()> {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.channels.ap);
        attrs.put(FRAME_DATA, frame);
        attrs.put(TX_NO_CCK_RATE, &[]);
        self.nl.submit_frame(&attrs)
    }

    pub fn tune(&self, next: u8, pairing: bool) -> io::Result<()> {
        let mut channel = self.channels.channel.lock().unwrap();
        self.channels.check_parent(&self.nl, *channel)?;
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.channels.ap);
        self.nl.apply(STOP_AP, &attrs)?;
        self.start_ap(next, pairing)?;
        *channel = next;
        Ok(())
    }

    fn start_ap(&self, channel: u8, pairing: bool) -> io::Result<()> {
        self.beacon(channel, pairing, true).map_err(|e| {
            io::Error::other(format!(
                "radio rejected Xbox beacon on channel {channel}: {e}"
            ))
        })?;
        // The receiver uses 6 Mb/s as the basic rate on both bands.
        let mut rates = Attributes::default();
        rates.number(IFINDEX, self.channels.ap);
        rates.put(BASIC_RATES, &[12]);
        self.nl
            .apply(SET_BSS, &rates)
            .map_err(|e| io::Error::other(format!("setting Xbox basic rate: {e}")))
    }

    pub fn pairing(&self, enabled: bool) -> io::Result<()> {
        let channel = *self.channels.channel.lock().unwrap();
        self.beacon(channel, enabled, false)
    }

    fn beacon(&self, channel: u8, pairing: bool, start: bool) -> io::Result<()> {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.channels.ap);
        attrs.put(
            BEACON_HEAD,
            &wire::beacon_frame(self.channels.mac, channel, pairing),
        );
        if start {
            attrs.number(BEACON_INTERVAL, 100);
            attrs.number(DTIM_PERIOD, 1);
            attrs.number(FREQ, frequency(channel));
            attrs.number(WIDTH, 1); // 20 MHz
            attrs.put(SSID, b"Xax");
            attrs.number(HIDDEN_SSID, 1);
            attrs.put(PRIVACY, &[]);
        }
        self.nl
            .apply(if start { START_AP } else { SET_BEACON }, &attrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_receiver_scans_permitted_channels() {
        let allowed = CHANNELS
            .into_iter()
            .filter(|c| [1, 11, 36, 44, 161].contains(c))
            .collect::<Vec<_>>();
        assert_eq!(
            scan_order(
                Mode::Receiver {
                    ifindex: 9,
                    resume: None
                },
                36,
                allowed.clone()
            ),
            [36, 1, 44, 11, 161]
        );
        assert_eq!(scan_order(Mode::Share, 44, allowed.clone()), [44]);
        assert_eq!(scan_order(Mode::Dedicated(11), 11, allowed), [11]);
    }

    #[test]
    fn receiver_prefers_resume_then_saved_then_the_first_permitted_channel() {
        use ReconnectChannel::{Candidate, Confirmed};
        for (resume, saved, expected, first_channel) in [
            (Some(44), Some(1), 44, Confirmed),
            (Some(36), None, 36, Confirmed),
            (Some(52), Some(1), 1, Confirmed),
            (Some(52), Some(52), 36, Candidate),
            (None, Some(165), 165, Confirmed),
            (None, Some(36), 36, Confirmed),
            (None, Some(52), 36, Candidate),
            (None, None, 36, Candidate),
        ] {
            let mode = Mode::Receiver { ifindex: 7, resume };
            let first = check_channel(mode, None, &CHANNELS).unwrap();
            let mut scan = scan_order(mode, first, CHANNELS.to_vec());
            assert_eq!(mode.prefer_saved(&mut scan, saved), first_channel);
            assert_eq!(scan[0], expected);
            assert!(CHANNELS.iter().all(|c| scan.contains(c)));
            assert_eq!(scan.len(), CHANNELS.len());
        }
        for mode in [Mode::Share, Mode::Dedicated(44)] {
            let mut scan = scan_order(mode, 44, CHANNELS.to_vec());
            assert_eq!(mode.prefer_saved(&mut scan, Some(1)), Candidate);
            assert_eq!(scan, [44]);
        }
    }

    #[test]
    fn only_an_inactive_receiver_can_reuse_its_station_address() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("xax-flags-{}", std::process::id()));
        fs::create_dir(&dir)?;
        let receiver = Mode::Receiver {
            ifindex: 7,
            resume: None,
        };
        let mac = [0x62, 0x45, 0xb4, 1, 2, 3];
        let mut station = Attributes::default();
        station.put(MAC, &mac);
        let check = |mode| check_address(mode, station.bytes(), mac, &dir);
        assert!(check(receiver).is_err());
        fs::write(dir.join("flags"), "0x1002\n")?;
        assert!(check(Mode::Share).is_err());
        assert!(check(Mode::Dedicated(36)).is_err());
        check(receiver)?;
        fs::write(dir.join("flags"), "0x1003\n")?;
        assert!(check(receiver).is_err());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn adapter_uses_the_factory_identity_and_only_an_idle_permitted_channel() {
        // Same EEPROM as the simulated physical USB receiver.
        for address in [
            "6c:5d:3a:01:e7:81",
            "60:45:bd:01:e7:81",
            "62:45:bd:01:e7:81",
        ] {
            assert_eq!(
                receiver_address(address).unwrap(),
                [0x62, 0x45, 0xbd, 1, 0xe7, 0x81]
            );
        }
        for address in [
            "",
            "01:45:bd:01:e7:81",
            "00:00:00:00:00:00",
            "6c:5d:3a:1:e7:81",
            "6c:5d:3a:01:e7:81:ff",
        ] {
            assert!(receiver_address(address).is_err());
        }
        let mode = Mode::Receiver {
            ifindex: 7,
            resume: None,
        };
        assert_eq!(check_channel(mode, None, &CHANNELS).unwrap(), 36);
        assert_eq!(check_channel(mode, None, &[1, 149]).unwrap(), 149);
        assert_eq!(check_channel(mode, None, &[6]).unwrap(), 6);
        assert!(check_channel(mode, None, &[]).is_err());
        assert!(check_channel(mode, Some(5180), &CHANNELS).is_err());
        let resumed = Mode::Receiver {
            ifindex: 8,
            resume: Some(44),
        };
        assert_eq!(check_channel(resumed, None, &CHANNELS).unwrap(), 44);
        assert_eq!(check_channel(resumed, None, &[1, 36, 48]).unwrap(), 36);
        assert!(check_channel(resumed, Some(5220), &CHANNELS).is_err());
    }

    #[test]
    fn generic_wake_capabilities_are_not_controller_triggers() {
        let mut data = Attributes::default();
        data.put(WOWLAN_TRIGGERS_SUPPORTED, &[]);
        assert_eq!(wake_support(&[]), wake_support(data.bytes()));
        let mut generic = Attributes::default();
        generic.put(1, &[]); // NL80211_WOWLAN_TRIG_ANY
        generic.put(4, &[0; 16]); // NL80211_WOWLAN_TRIG_PKT_PATTERN
        let mut data = Attributes::default();
        data.put(WOWLAN_TRIGGERS_SUPPORTED | 0x8000, generic.bytes());
        assert!(wake_support(data.bytes()).contains("no Xbox trigger"));
    }

    #[test]
    fn shared_channel_never_retunes_wifi() {
        for ch in CHANNELS {
            assert_eq!(
                check_channel(Mode::Share, Some(frequency(ch)), &CHANNELS).unwrap(),
                ch
            );
            assert!(check_channel(Mode::Dedicated(ch), Some(frequency(ch)), &CHANNELS).is_err());
        }
        for freq in [None, Some(5260), Some(2417)] {
            assert!(check_channel(Mode::Share, freq, &CHANNELS).is_err());
        }
        let error = check_channel(Mode::Share, Some(6135), &CHANNELS).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("6 GHz connection was left unchanged")
        );
        assert_eq!(
            check_channel(Mode::Dedicated(36), None, &CHANNELS).unwrap(),
            36
        );
        assert!(check_channel(Mode::Dedicated(52), None, &CHANNELS).is_err());
    }

    #[test]
    fn only_enabled_initiating_channels() {
        for flag in [None, Some(2), Some(3), Some(5), Some(16)] {
            let mut f = Attributes::default();
            f.number(1, 5180);
            if let Some(flag) = flag {
                f.put(flag, &[]);
            }
            for ty in [0, 1, 1, BANDS] {
                let mut nest = Attributes::default();
                nest.put(ty, f.bytes());
                f = nest;
            }
            let mut split = Attributes::default();
            split.put(BANDS, &[]);
            split.put(BANDS, get(f.bytes(), BANDS).unwrap());
            assert_eq!(allowed(split.bytes(), 36), flag.is_none());
            assert!(!allowed(f.bytes(), 40));
        }
    }

    fn combination(groups: &[(u32, &[u32])], total: u32, channels: u32) -> Attributes {
        let mut limits = Attributes::default();
        for (i, &(max, roles)) in groups.iter().enumerate() {
            let mut types = Attributes::default();
            for &role in roles {
                types.put(role as u16, &[]);
            }
            let mut limit = Attributes::default();
            limit.number(1, max);
            limit.put(2, types.bytes());
            limits.put(i as u16, limit.bytes());
        }
        let mut combo = Attributes::default();
        combo.put(1, limits.bytes());
        combo.number(2, total);
        combo.number(4, channels);
        combo
    }

    fn supports(combos: &[&Attributes], software_monitor: bool) -> bool {
        let mut radio = Attributes::default();
        if software_monitor {
            let mut software = Attributes::default();
            software.put(MONITOR as u16, &[]);
            radio.put(SOFTWARE, software.bytes());
        }
        let mut all = Attributes::default();
        for (i, combo) in combos.iter().enumerate() {
            all.put(i as u16, combo.bytes());
        }
        radio.put(COMBINATIONS, all.bytes());
        sharing_supported(radio.bytes())
    }

    #[test]
    fn sharing_checks_each_driver_combination_independently() {
        // Model the Linux iwlwifi/mvm and ath9k limits. These exercise
        // nl80211 admission only, before actual interface creation.
        const P2P: &[u32] = &[8, 9]; // client, group owner
        const DEVICE: &[u32] = &[10];
        let intel_dual = combination(&[(1, &[STATION]), (1, P2P), (1, DEVICE)], 3, 2);
        let intel_same = combination(&[(1, &[STATION]), (1, &[AP, 8, 9]), (1, DEVICE)], 3, 1);
        assert!(!supports(&[&intel_dual], true));
        assert!(supports(&[&intel_dual, &intel_same], true));
        assert!(!supports(&[&intel_dual, &intel_same], false));
        let ath9k = combination(&[(2048, &[STATION]), (8, &[AP, 7]), (1, P2P)], 2048, 1);
        assert!(supports(&[&ath9k], true));
        let ap_only = combination(&[(2, &[AP])], 2, 1);
        assert!(!supports(&[&intel_dual, &ap_only], true));
        let hardware_monitor = combination(&[(1, &[AP]), (2, &[STATION, MONITOR])], 3, 1);
        assert!(supports(&[&hardware_monitor], false));
    }

    #[test]
    fn separate_and_shared_hardware_limits_respect_software_monitor() {
        for (max, roles, expected) in [
            (2, vec![(1, &[STATION][..]), (1, &[AP][..])], true),
            (2, vec![(2, &[STATION, AP][..])], true),
            (1, vec![(2, &[STATION, AP][..])], false),
            (2, vec![(1, &[STATION, AP][..])], false),
            (2, vec![(1, &[STATION][..])], false),
        ] {
            assert_eq!(supports(&[&combination(&roles, max, 1)], true), expected);
        }
    }
}
