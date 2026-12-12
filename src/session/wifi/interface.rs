//! Use a separate AP for hardware ACKs and timed beacons, and a passive
//! monitor alongside it for Xbox management subtypes and QoS frames.
//! The original managed interface is only queried unless --pause-nm is explicit.
mod health;

use super::netlink::{self, Attributes, Nl80211, attributes, get, number};
use crate::wire::{self, Mac};
use std::{
    fs, io,
    path::Path,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const GET_WIPHY: u8 = 1;
const GET_INTERFACE: u8 = 5;
const SET_INTERFACE: u8 = 6;
const NEW_INTERFACE: u8 = 7;
const SET_BEACON: u8 = 14;
const START_AP: u8 = 15;
const SET_BSS: u8 = 25;
const FRAME: u8 = 59;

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
    Share,
}

// Only channels used by the Xbox radio, in MHz. Never request DFS or 6 GHz.
const CHANNELS: [u8; 12] = [1, 6, 11, 36, 40, 44, 48, 149, 153, 157, 161, 165];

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

fn check_channel(mode: Mode, current: Option<u32>) -> io::Result<u8> {
    match (mode, current) {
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

pub(super) fn index(path: &Path) -> io::Result<u32> {
    fs::read_to_string(path.join("ifindex"))?
        .trim()
        .parse()
        .map_err(|_| invalid())
}

fn active_frequency(data: &[u8], path: &Path) -> io::Result<Option<u32>> {
    if number(data, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("select a managed Wi-Fi interface"));
    }
    // Linux returns EINVAL when reading carrier on a closed interface.
    let connected = match fs::read_to_string(path.join("carrier")) {
        Err(e)
            if e.raw_os_error() == Some(nix::libc::EINVAL)
                && fs::read_to_string(path.join("operstate"))?.trim() == "down" =>
        {
            "0".to_owned()
        }
        other => other?,
    };
    let mhz = number(data, FREQ);
    if connected.trim() == "1" && mhz.is_none() {
        return Err(io::Error::other(
            "cannot determine connected Wi-Fi frequency",
        ));
    }
    if connected.trim() != "1" && mhz.is_some() {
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

pub(super) struct Plan {
    nl: Nl80211,
    phy: u32,
    parent: u32,
    pub mac: Mac,
    pub channel: u8,
    shared: bool,
    saved: bool,
}

impl Plan {
    pub fn inspect(name: &str, mode: Mode) -> io::Result<Self> {
        if let Mode::Dedicated(_) = mode {
            check_channel(mode, None)?;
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
        println!(
            "{name} · phy{phy} · {}",
            driver.file_name().unwrap_or_default().to_string_lossy()
        );
        let nl = Nl80211::open()
            .map_err(|e| io::Error::new(e.kind(), format!("nl80211 unavailable: {e}")))?;
        let station = query(&nl, parent)?;
        if number(&station, WIPHY) != Some(phy) {
            return Err(invalid());
        }
        let current = active_frequency(&station, &path)?;
        let mut attrs = Attributes::default();
        attrs.number(WIPHY, phy);
        attrs.put(SPLIT_WIPHY_DUMP, &[]);
        let hardware = nl.dump(GET_WIPHY, &attrs)?;
        if number(&hardware, WIPHY) != Some(phy)
            || attributes(&hardware).any(|(key, value)| key == WIPHY && value != phy.to_ne_bytes())
        {
            return Err(invalid());
        }
        let supported = get(&hardware, SUPPORTED).ok_or_else(invalid)?;
        let software = get(&hardware, SOFTWARE).unwrap_or_default();
        let ap = get(supported, AP as u16).is_some();
        let monitor =
            get(supported, MONITOR as u16).is_some() || get(software, MONITOR as u16).is_some();
        let channels: Vec<_> = CHANNELS
            .into_iter()
            .filter(|&c| allowed(&hardware, c))
            .collect();
        let sharing = sharing_supported(&hardware);
        println!(
            "AP {ap} · monitor {monitor} · concurrent station {sharing} · available Xbox channels {channels:?}"
        );
        if !ap || !monitor {
            return Err(io::Error::other(
                "both AP and monitor interfaces are required",
            ));
        }
        let channel = check_channel(mode, current)?;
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
        // Do not compete with a second managed connection or an existing AP.
        for other in fs::read_dir("/sys/class/net")? {
            let p = other?.path();
            if p != path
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
        let digest = openssl::sha::sha256(permanent.trim().as_bytes());
        let mac = [0x62, 0x45, 0xbd, digest[0], digest[1], digest[2]];
        if get(&station, MAC) == Some(&mac) {
            return Err(io::Error::other("Wi-Fi address conflict"));
        }
        Ok(Self {
            nl,
            phy,
            parent,
            mac,
            channel,
            shared: mode == Mode::Share,
            saved: false,
        })
    }

    pub fn use_saved(&mut self, mac: Mac) -> io::Result<()> {
        if get(&query(&self.nl, self.parent)?, MAC) == Some(&mac) {
            return Err(io::Error::other("Wi-Fi address conflict"));
        }
        self.mac = mac;
        self.saved = true;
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
        if role == AP {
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
            shared_monitor: self.shared.then_some(monitor_name),
            saved: self.saved,
            ap,
            mac: self.mac,
            channel: self.channel,
        };
        channels.check_parent(&self.nl)?;
        let interfaces = Interfaces {
            nl: self.nl,
            channels,
            monitor,
        };
        interfaces.beacon(false, true).map_err(|e| {
            io::Error::other(format!(
                "radio rejected Xbox beacon or concurrent channel: {e}"
            ))
        })?;
        // Some firmware chooses the first basic rate even when a frame
        // requests OFDM. The Xbox adapter uses 6 Mb/s on both bands.
        let mut rates = Attributes::default();
        rates.number(IFINDEX, ap);
        rates.put(BASIC_RATES, &[12]);
        interfaces
            .nl
            .apply(SET_BSS, &rates)
            .map_err(|e| io::Error::other(format!("setting Xbox basic rate: {e}")))?;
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
    saved: bool,
    ap: u32,
    mac: Mac,
    channel: u8,
}

impl Channels {
    fn check_parent(&self, nl: &Nl80211) -> io::Result<()> {
        if self.saved {
            super::saved::require_unplugged()?;
        }
        let parent = query(nl, self.parent)?;
        let expected = self
            .shared_monitor
            .as_ref()
            .map(|_| frequency(self.channel));
        if number(&parent, IFTYPE) != Some(STATION) || number(&parent, FREQ) != expected {
            return Err(io::Error::other(
                "Wi-Fi connection changed. Stopping Xbox Wi-Fi instead of retuning the network",
            ));
        }
        Ok(())
    }

    fn check(&self, nl: &Nl80211) -> io::Result<()> {
        self.check_parent(nl)?;
        let info = query(nl, self.ap)?;
        let mhz = number(&info, FREQ);
        let role = number(&info, IFTYPE);
        let same_address = get(&info, MAC) == Some(&self.mac);
        if mhz != Some(frequency(self.channel)) || role != Some(AP) || !same_address {
            return Err(io::Error::other(format!(
                "temporary Xbox AP changed or stopped (frequency {mhz:?}, type {role:?}, address unchanged {same_address})"
            )));
        }
        Ok(())
    }

    // A slow network driver must never block input delivery while we check
    // for roaming or interface changes. A separate netlink socket is read-only.
    pub fn guard(self, stop: &AtomicBool, run: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let nl = Nl80211::open()?;
        thread::scope(|scope| {
            let (done, rx) = mpsc::channel::<()>();
            let watcher = scope.spawn(move || {
                let mut health = self.shared_monitor.as_deref().and_then(health::Watch::new);
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(Duration::from_secs(1))
                {
                    if let Err(e) = self.check(&nl) {
                        stop.store(true, Ordering::Relaxed);
                        return Err(e);
                    }
                    if let Some(watch) = &mut health
                        && watch.stalled(self.parent)
                    {
                        stop.store(true, Ordering::Relaxed);
                        return Err(io::Error::other(
                            "Shared Wi-Fi stopped receiving on both the station and controller monitor. Stopping Xbox Wi-Fi. Check Wi-Fi connectivity before retrying",
                        ));
                    }
                }
                Ok(())
            });
            let result = run();
            drop(done);
            watcher.join().unwrap().and(result)
        })
    }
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
        self.nl
            .query(FRAME, &attrs)
            .map(drop)
            .map_err(|e| io::Error::other(format!("Xbox management reply rejected: {e}")))
    }

    pub fn beacon(&self, pairing: bool, start: bool) -> io::Result<()> {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.channels.ap);
        attrs.put(
            BEACON_HEAD,
            &wire::beacon_frame(self.channels.mac, self.channels.channel, pairing),
        );
        if start {
            attrs.number(BEACON_INTERVAL, 100);
            attrs.number(DTIM_PERIOD, 1);
            attrs.number(FREQ, frequency(self.channels.channel));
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
    fn shared_channel_never_retunes_wifi() {
        for ch in CHANNELS {
            assert_eq!(check_channel(Mode::Share, Some(frequency(ch))).unwrap(), ch);
            assert!(check_channel(Mode::Dedicated(ch), Some(frequency(ch))).is_err());
        }
        for freq in [None, Some(5260), Some(2417)] {
            assert!(check_channel(Mode::Share, freq).is_err());
        }
        let error = check_channel(Mode::Share, Some(6135)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("6 GHz connection was left unchanged")
        );
        assert_eq!(check_channel(Mode::Dedicated(36), None).unwrap(), 36);
        assert!(check_channel(Mode::Dedicated(52), None).is_err());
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
