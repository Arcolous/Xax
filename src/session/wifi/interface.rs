// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Use a separate AP for hardware ACKs and timed beacons, and a passive
//! monitor alongside it for Xbox management subtypes and QoS frames.
//! Only a disconnected station can be reserved for Xbox use.
mod capabilities;
mod combinations;
mod discovery;
mod evidence;
pub(super) mod fixture;
mod health;
pub(super) mod isolation;
mod nearby;
mod plan;
mod play_scans;
pub(super) mod powersave;
pub(super) mod report;
#[cfg(test)]
mod split_lab;
mod survey;
mod suspend;
#[cfg(all(test, xax_wake_lab))]
mod wake_lab;
pub(super) mod wow;

use super::hardware::{
    ControllerDelivery, Device, Feedback, RadioPolicy, SharedRole, TxCapabilities,
};
use super::netlink::{self, Attributes, Nl80211, attributes, get, number, values};
use super::{nm, pairing, passive, roam, saved};
use crate::session::ReconnectChannel;
use crate::wire::{self, Mac};
use combinations::{Radio, Sharing};
pub(super) use nearby::{Nearby, STRONG_AP, nearby_channels};
pub(super) use plan::{Observer, Plan, rejection};
pub(super) use report::report;
use std::{
    fs, io,
    os::unix::net::UnixStream,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use survey::Survey;
pub(super) use survey::{Admission, probe};

const GET_WIPHY: u8 = 1;
const SET_WIPHY: u8 = 2;
const GET_INTERFACE: u8 = 5;
const SET_INTERFACE: u8 = 6;
const NEW_INTERFACE: u8 = 7;
const SET_BEACON: u8 = 14;
const START_AP: u8 = 15;
const STOP_AP: u8 = 16;
const NEW_STATION: u8 = 19;
const DEL_STATION: u8 = 20;
const SET_BSS: u8 = 25;

// Stable values from linux/nl80211.h.
pub(super) const WIPHY: u16 = 1;
pub(super) const IFINDEX: u16 = 3;
const IFNAME: u16 = 4;
const IFTYPE: u16 = 5;
const MAC: u16 = 6;
const BEACON_INTERVAL: u16 = 12;
const DTIM_PERIOD: u16 = 13;
const BEACON_HEAD: u16 = 14;
const STA_AID: u16 = 16;
const STA_LISTEN_INTERVAL: u16 = 18;
const STA_SUPPORTED_RATES: u16 = 19;
const BANDS: u16 = 22;
const MONITOR_FLAGS: u16 = 23;
const SUPPORTED: u16 = 32;
const BASIC_RATES: u16 = 36;
const WIPHY_TXQ_PARAMS: u16 = 37;
const FREQ: u16 = 38;
pub(super) const FRAME_DATA: u16 = 51;
const SSID: u16 = 52;
const STA_FLAGS2: u16 = 67;
const PRIVACY: u16 = 70;
const TX_FRAME_TYPES: u16 = 99;
const FRAME_TYPE: u16 = 101;
const CONTROL_PORT_ETHERTYPE: u16 = 102;
const WOWLAN_TRIGGERS_SUPPORTED: u16 = 118;
const COMBINATIONS: u16 = 120;
const SOFTWARE: u16 = 121;
const HIDDEN_SSID: u16 = 126;
const STA_WME: u16 = 129;
const TX_NO_CCK_RATE: u16 = 135;
const WIDTH: u16 = 159;
const STA_CAPABILITY: u16 = 171;
const SPLIT_WIPHY_DUMP: u16 = 174;
const SOCKET_OWNER: u16 = 204;
const MLO_LINKS: u16 = 312;
const MLO_LINK_ID: u16 = 313;

const STATION: u32 = 2;
const AP: u32 = 3;
const MONITOR: u32 = 6;
const P2P_GO: u32 = 9;
pub(super) const XBOX_BEACON_TU: u16 = 100;
// ETH_P_802_EX1, local to the private AP and its AF_PACKET metadata.
pub(super) const GIP_PROTOCOL: u16 = 0x88b5;
pub(super) const SETUP_RATE: u8 = 12; // 6 Mb/s in 500 kb/s units
pub(super) const LOWER_RATE: u8 = 36; // 18 Mb/s
pub(super) const STEREO_RATE: u8 = 48; // 24 Mb/s
pub(super) const HIGHER_RATE: u8 = 72; // 36 Mb/s
pub(super) const HIGHEST_RATE: u8 = 108; // 54 Mb/s

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Mode {
    Dedicated(Option<u8>),
    Receiver { ifindex: u32, resume: Option<u8> },
    Share,
    // Disconnected phase of shared mode. Wi-Fi activation takes priority.
    Independent,
}

// Try both bands early instead of crossing nine 5 GHz channels before
// advertising on 2.4 GHz. The kernel still filters every channel.
pub(super) const CHANNELS: [u8; 12] = [36, 1, 40, 6, 44, 11, 48, 149, 153, 157, 161, 165];

pub(super) fn frequency(channel: u8) -> u32 {
    let base = if channel <= 11 { 2407 } else { 5000 };
    base + 5 * u32::from(channel)
}

pub(super) fn xbox_channel(mhz: u32) -> Option<u8> {
    CHANNELS.into_iter().find(|&ch| frequency(ch) == mhz)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ChannelAccess {
    #[default]
    Unavailable,
    StationOnly,
    Initiate,
}

fn channel_access(phy: &[u8], channel: u8) -> ChannelAccess {
    // NL80211_BAND_ATTR_FREQS, then FREQUENCY_ATTR_FREQ / DISABLED / NO_IR / RADAR / NO_20MHZ.
    // NO_IR can describe an existing station, never a new Xbox beacon.
    let entry = values(phy, BANDS)
        .flat_map(attributes)
        .flat_map(|(_, band)| values(band, 1))
        .flat_map(attributes)
        .find(|(_, entry)| number(entry, 1) == Some(frequency(channel)));
    match entry {
        Some((_, e)) if [2, 5, 16].iter().all(|&flag| get(e, flag).is_none()) => {
            // The opt-in hardware test can only remove beacon permission.
            #[cfg(test)]
            if channel >= 36 && split_lab::restricted(phy) {
                return ChannelAccess::StationOnly;
            }
            if get(e, 3).is_some() {
                ChannelAccess::StationOnly
            } else {
                ChannelAccess::Initiate
            }
        }
        _ => ChannelAccess::Unavailable,
    }
}

fn allowed(phy: &[u8], channel: u8) -> bool {
    channel_access(phy, channel) == ChannelAccess::Initiate
}

fn permitted_channels(phy: &[u8]) -> Vec<u8> {
    CHANNELS
        .into_iter()
        .filter(|&ch| allowed(phy, ch))
        .collect()
}

// GET_INTERFACE moves the channel definition into NL80211_ATTR_MLO_LINKS
// for a multi-link device. A single complete link gives us one unambiguous
// primary channel. Never pick a link, or treat an unresolved link as idle.
fn station_link(station: &[u8]) -> io::Result<&[u8]> {
    let [links, freq, width] =
        netlink::fields(station, [MLO_LINKS, FREQ, WIDTH]).ok_or_else(invalid)?;
    let Some(links) = links else {
        return Ok(station);
    };
    let (index, link) = attributes(links).next().ok_or_else(invalid)?;
    if links.len() != 4 + link.len().next_multiple_of(4) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Xbox Wireless needs a single Wi-Fi link to determine the shared channel",
        ));
    }
    let [Some([id]), Some(addr), Some(mhz), Some(link_width)] =
        netlink::fields(link, [MLO_LINK_ID, MAC, FREQ, WIDTH]).ok_or_else(invalid)?
    else {
        return Err(super::station_changed());
    };
    if *id >= 15
        || index != u16::from(*id) + 1
        || addr.len() != 6
        || addr[0] & 1 != 0
        || addr == [0; 6]
        || mhz.len() != 4
        || mhz == [0; 4]
        || link_width.len() != 4
        || freq.is_some_and(|v| v != mhz)
        || width.is_some_and(|v| v != link_width)
    {
        return Err(invalid());
    }
    Ok(link)
}

fn station_uses(station: &[u8], mac: Mac) -> io::Result<bool> {
    let link = station_link(station)?;
    Ok(get(station, MAC) == Some(&mac) || get(link, MAC) == Some(&mac))
}

fn check_shared_width(link: &[u8]) -> io::Result<()> {
    // nl80211_chan_width values 6..12 describe channels narrower than
    // the Xbox AP. Wider channels can share their primary 20 MHz.
    if matches!(number(link, WIDTH), Some(6..=12)) {
        return Err(io::Error::new(
            io::ErrorKind::NetworkDown,
            "Xbox Wireless cannot share a Wi-Fi channel narrower than 20 MHz",
        ));
    }
    Ok(())
}

impl Sharing {
    fn check(self, station: &[u8], interval: impl FnOnce() -> Option<u16>) -> io::Result<()> {
        if self == Self::Unsupported {
            return Err(io::Error::other(
                "radio does not advertise AP and monitor alongside a station",
            ));
        }
        check_shared_width(station_link(station)?)?;
        // The station's BSS parameters are optional. If unavailable, the
        // kernel still checks the combination when starting the AP.
        if self == Self::MatchBeacon
            && let Some(tu) = interval()
            && tu != XBOX_BEACON_TU
        {
            return Err(io::Error::other(format!(
                "this radio requires matching beacon intervals. Wi-Fi uses {tu} TU and Xbox Wireless uses {XBOX_BEACON_TU} TU"
            )));
        }
        Ok(())
    }
}

fn preferred_channel(available: &[u8], resume: Option<u8>) -> io::Result<u8> {
    available
        .iter()
        .copied()
        .min_by_key(|&ch| (Some(ch) != resume, ch < 36, ch))
        .ok_or_else(|| io::Error::other("no permitted Xbox channel on this adapter"))
}

fn check_channel(mode: Mode, current: Option<u32>, available: &[u8]) -> io::Result<u8> {
    let channel = match (mode, current) {
        (Mode::Receiver { resume, .. }, None) => preferred_channel(available, resume),
        (Mode::Receiver { .. }, Some(_)) => Err(io::Error::other(
            "Xbox adapter is being used for Wi-Fi. Leave the station disconnected",
        )),
        (Mode::Dedicated(None) | Mode::Independent, None) => preferred_channel(available, None),
        (Mode::Dedicated(Some(ch)), None) if CHANNELS.contains(&ch) => Ok(ch),
        (Mode::Dedicated(_), None) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsupported Xbox wireless channel",
        )),
        (Mode::Dedicated(_), Some(_)) => Err(io::Error::other(
            "Wi-Fi is already in use. Use --share on a compatible channel or choose an idle radio",
        )),
        (Mode::Share, None) | (Mode::Independent, Some(_)) => Err(super::station_changed()),
        (Mode::Share, Some(mhz)) => xbox_channel(mhz).ok_or_else(|| {
            io::Error::other(format!(
                "cannot share {mhz} MHz with Xbox Wireless. No channel change requested"
            ))
        }),
    }?;
    if !available.contains(&channel) {
        return Err(io::Error::other(format!(
            "Xbox Wireless cannot start on channel {channel}"
        )));
    }
    Ok(channel)
}

pub(super) fn unicast_address(permanent: &str) -> io::Result<Mac> {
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
    Ok(factory)
}

pub(super) fn card_address(permanent: &str) -> Mac {
    let digest = openssl::sha::sha256(permanent.as_bytes());
    [0x62, 0x45, 0xbd, digest[0], digest[1], digest[2]]
}

pub(super) fn receiver_address(permanent: &str) -> io::Result<Mac> {
    unicast_address(permanent).map(crate::usb::xbox_address)
}

// GET_SCAN reads cfg80211's cache. It never requests a scan.
fn scan_cache(nl: &Nl80211, parent: u32) -> io::Result<Vec<u8>> {
    const GET_SCAN: u8 = 32;
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, parent);
    nl.dump(GET_SCAN, &attrs)
}

pub(super) fn cached_channels(parent: u32) -> Nearby {
    Nl80211::open()
        .and_then(|nl| scan_cache(&nl, parent))
        .map(|rows| nearby_channels(&rows))
        .unwrap_or_default()
}

fn observations<'a>(
    results: &'a [u8],
    mac: &'a Mac,
    mhz: u32,
    associated: bool,
) -> impl Iterator<Item = (u32, &'a [u8])> {
    const BSS: u16 = 47;
    const BSS_BSSID: u16 = 1;
    const BSS_FREQUENCY: u16 = 2;
    const BSS_STATUS: u16 = 9;
    const ASSOCIATED: u32 = 1;
    const BSS_SEEN_MS_AGO: u16 = 10;
    attributes(results)
        .filter(move |&(kind, row)| {
            kind == BSS
                && get(row, BSS_BSSID) == Some(mac)
                && number(row, BSS_FREQUENCY) == Some(mhz)
                && (!associated || number(row, BSS_STATUS) == Some(ASSOCIATED))
        })
        .filter_map(|(_, row)| Some((number(row, BSS_SEEN_MS_AGO)?, row)))
}

fn last_seen_ms(results: &[u8], mac: &Mac, mhz: u32, associated: bool) -> Option<u32> {
    observations(results, mac, mhz, associated)
        .map(|(age, _)| age)
        .min()
}

#[derive(Clone, Copy, Default)]
pub(super) struct RecentAp {
    pub interval: Option<u16>,
}

// NetworkManager can retain a BSSID after cfg80211 expires it. Check the
// kernel's cache on this exact station before asking the supplicant to roam.
pub(super) fn recent_aps(parent: u32) -> io::Result<impl Fn(&str, u32) -> Option<RecentAp>> {
    let results = scan_cache(&Nl80211::open()?, parent)?;
    Ok(move |bssid: &str, mhz: u32| seen_recently(&results, &unicast_address(bssid).ok()?, mhz))
}

fn seen_recently(results: &[u8], mac: &Mac, mhz: u32) -> Option<RecentAp> {
    const BSS_BEACON_INTERVAL: u16 = 4;
    // Only the freshest observation of this exact BSSID and frequency can
    // supply an interval. Ambiguous or absent values stay unknown.
    let mut latest = None;
    for (age, row) in observations(results, mac, mhz, false).filter(|(age, _)| *age < 25_000) {
        let interval = netlink::fields(row, [BSS_BEACON_INTERVAL])
            .and_then(|[value]| value)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u16::from_ne_bytes)
            .filter(|&tu| tu != 0);
        match latest {
            Some((earlier, _)) if earlier < age => (),
            Some((t, other)) if t == age && other != interval => latest = Some((age, None)),
            _ => latest = Some((age, interval)),
        }
    }
    latest.map(|(_, interval)| RecentAp { interval })
}

pub(super) fn interface_up(path: &Path) -> io::Result<bool> {
    let flags = fs::read_to_string(path.join("flags"))?;
    let flags =
        u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16).map_err(|_| invalid())?;
    Ok(flags & nix::libc::IFF_UP as u32 != 0)
}

fn check_address(mode: Mode, station: &[u8], mac: Mac, path: &Path) -> io::Result<()> {
    if !station_uses(station, mac)? {
        return Ok(());
    }
    // The original receiver can already expose its Xbox BSSID as the
    // factory address. mac80211 only permits sharing it with a down station.
    if matches!(mode, Mode::Receiver { .. }) && !interface_up(path)? {
        return Ok(());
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Link {
    Blocked,
    Connected,
    Disconnected,
}

pub(super) fn link(path: &Path) -> io::Result<Link> {
    for entry in fs::read_dir(path.join("phy80211"))? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b"rfkill")
            && (fs::read_to_string(entry.path().join("soft"))?.trim() != "0"
                || fs::read_to_string(entry.path().join("hard"))?.trim() != "0")
        {
            return Ok(Link::Blocked);
        }
    }
    Ok(if carrier(path)? {
        Link::Connected
    } else {
        Link::Disconnected
    })
}

// A carrier transition invalidates a previous shared-mode failure. Include
// ifindex so a replacement card never inherits the old card's standby state.
pub(super) fn connection(path: &Path) -> io::Result<(u32, u64)> {
    let count = fs::read_to_string(path.join("carrier_changes"))?;
    Ok((index(path)?, count.trim().parse().map_err(|_| invalid())?))
}

fn managed_station(data: &[u8]) -> io::Result<()> {
    if number(data, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("select a managed Wi-Fi interface"));
    }
    Ok(())
}

// APs also report ARPHRD_ETHER. Check the actual nl80211 interface type
// before offering a station or enabling its service, even when offline.
pub(super) fn station_id(name: &str) -> io::Result<(u32, u32)> {
    computer(name, Mode::Share)?;
    let path = Path::new("/sys/class/net").join(name);
    let parent = index(&path)?;
    #[cfg(not(xax_simulated_station))]
    let data = query(&Nl80211::open()?, parent)?;
    #[cfg(xax_simulated_station)]
    let data = fs::read(path.join("get_interface"))?;
    managed_station(&data)?;
    let phy = number(&data, WIPHY).ok_or_else(invalid)?;
    if number(&data, IFINDEX) != Some(parent)
        || get(&data, IFNAME).and_then(|v| v.strip_suffix(&[0])) != Some(name.as_bytes())
        || fs::read_to_string(path.join("phy80211/index"))?
            .trim()
            .parse()
            != Ok(phy)
    {
        return Err(invalid());
    }
    Ok((phy, parent))
}

fn active_frequency(data: &[u8], path: &Path) -> io::Result<Option<u32>> {
    managed_station(data)?;
    let connected = carrier(path)?;
    let mhz = number(station_link(data)?, FREQ);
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

// Validate the explicit interface even while waiting for a dongle. Never
// start a second session on an Xbox station passed as the computer card.
pub(super) fn computer(name: &str, mode: Mode) -> io::Result<()> {
    if let Mode::Dedicated(_) = mode {
        check_channel(mode, None, &CHANNELS)?;
    }
    if receiver_adapter(name)?.is_some() {
        return Err(io::Error::other(
            "select a computer Wi-Fi card, use xax run for Xbox adapters",
        ));
    }
    Ok(())
}

pub(super) fn receiver_adapter(name: &str) -> io::Result<Option<crate::usb::Adapter>> {
    let radio = Path::new("/sys/class/net").join(name).join("phy80211");
    let device = radio
        .join("device")
        .canonicalize()
        .map_err(|_| io::Error::other(format!("{name} has no Wi-Fi radio")))?;
    if let Some(parent) = device.parent()
        && parent.join("idVendor").try_exists()?
    {
        return crate::usb::adapter_at(parent);
    }
    Ok(None)
}

fn prefer_channel(scan: &mut [u8], channel: u8) {
    if let Some(index) = scan.iter().position(|&c| c == channel) {
        scan[..=index].rotate_right(1);
    }
}

impl Mode {
    pub fn is_shared(self) -> bool {
        matches!(self, Self::Share | Self::Independent)
    }

    pub fn automatic_channels(self) -> bool {
        matches!(
            self,
            Self::Receiver { .. } | Self::Dedicated(None) | Self::Independent
        )
    }

    // Restrict the plan before exposing it to pairing, reconnect or optimization.
    pub(super) fn scan_order(self, mut available: Vec<u8>, first: u8) -> Vec<u8> {
        prefer_channel(&mut available, first);
        if !self.automatic_channels() {
            // A connected station never permits scanning, even when the
            // group owner has a separate, fixed channel.
            available.truncate(1);
        }
        available
    }

    // Inspection already put any permitted resume channel first. A saved
    // hint cannot displace it or add a channel to the approved list.
    pub fn prefer_saved(self, scan: &mut [u8], saved: Option<u8>) -> ReconnectChannel {
        if let Self::Receiver {
            resume: Some(ch), ..
        } = self
            && ch == scan[0]
        {
            return ReconnectChannel::Confirmed;
        }
        if let Some(ch) = saved {
            prefer_channel(scan, ch);
            // A card returning from dedicated mode may have learned a
            // 2.4 GHz channel. Keep it next in line behind the first
            // permitted 5 GHz channel while waiting for Wi-Fi.
            if self == Self::Independent
                && ch <= 11
                && let Some(&five) = scan.iter().find(|&&candidate| candidate >= 36)
            {
                prefer_channel(scan, five);
            }
            if scan[0] == ch {
                return ReconnectChannel::Confirmed;
            }
        }
        ReconnectChannel::Candidate
    }
}

pub(super) struct Interfaces {
    pub policy: RadioPolicy,
    nl: Nl80211,
    pub feedback: Option<super::feedback::Listener>,
    pub channels: Channels,
    pub monitor: u32,
}

#[derive(Clone, Default)]
enum Station {
    #[default]
    Exclusive,
    Shared {
        name: String,
        monitor: Option<u32>,
        watch: Arc<nm::StationWatch>,
    },
}

impl Station {
    fn shared(name: String, monitor: Option<u32>, watch: nm::StationWatch) -> Self {
        Self::Shared {
            name,
            monitor,
            watch: Arc::new(watch),
        }
    }

    fn watch(&self) -> Option<&Arc<nm::StationWatch>> {
        match self {
            Self::Shared { watch, .. } => Some(watch),
            Self::Exclusive => None,
        }
    }

    fn sharing(&self) -> bool {
        self.watch()
            .is_some_and(|w| w.phase() == nm::Phase::Sharing)
    }

    fn channel(&self, xbox: u8) -> u8 {
        self.watch().map_or(xbox, |w| w.station_channel(xbox))
    }

    fn can_tune(&self) -> io::Result<()> {
        if let Some(watch) = self.watch() {
            watch.check()?;
            if watch.phase() != nm::Phase::Idle {
                return Err(super::station_changed());
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct Channels {
    parent: u32,
    phy: u32,
    station: Station,
    preference: roam::Preference,
    ap: u32,
    ap_role: u32,
    mac: Mac,
    // Serialize AP restarts with the off-thread health check only.
    channel: Arc<Mutex<u8>>,
}

#[derive(Default)]
struct ScanTiming {
    requested: bool,
    attempts_left: u8,
    rechecked: bool,
}

impl ScanTiming {
    fn update(&mut self, active: bool, degraded: bool, apply: impl FnOnce(bool) -> io::Result<()>) {
        if active != self.requested {
            self.requested = active;
            self.attempts_left = 2;
            self.rechecked = false;
        } else if active && degraded && !self.rechecked && self.attempts_left == 0 {
            // Activation can finish after both initial attempts. A poor
            // controller link permits one recheck of the same station's
            // default scan policy, never a roam or a scan request.
            self.rechecked = true;
            self.attempts_left = 1;
        }
        if self.attempts_left == 0 {
            return;
        }
        // A setup-time D-Bus request can race activation. Retry once on
        // the next health check, without blocking input or looping forever.
        match apply(active) {
            Ok(()) => self.attempts_left = 0,
            Err(e) => {
                self.attempts_left -= 1;
                eprintln!("Cannot update Wi-Fi background scan timing: {e}");
            }
        }
    }
}

// The carrier can remain down while the interface changes type or
// begins associating. Check again just before changing IFF_UP.
pub(super) fn check_idle_station(parent: u32, phy: u32) -> io::Result<()> {
    let station = query(&Nl80211::open()?, parent)?;
    if number(&station, WIPHY) != Some(phy) {
        return Err(super::station_changed());
    }
    check_station(&station, None)
}

fn check_station(parent: &[u8], expected: Option<u32>) -> io::Result<()> {
    if number(parent, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("Wi-Fi station interface changed"));
    }
    let link = station_link(parent)?;
    if number(link, FREQ) != expected {
        return Err(super::station_changed());
    }
    if expected.is_some() {
        check_shared_width(link)?;
    }
    Ok(())
}

impl Channels {
    pub(super) fn check_watch(&self) -> io::Result<()> {
        if let Some(watch) = self.station.watch() {
            watch.check()?;
        }
        Ok(())
    }

    fn check_parent(&self, nl: &Nl80211, channel: u8) -> io::Result<Vec<u8>> {
        self.check_watch()?;
        let station = query(nl, self.parent)?;
        if number(&station, WIPHY) != Some(self.phy)
            || (!matches!(self.station, Station::Exclusive) && station_uses(&station, self.mac)?)
        {
            return Err(io::Error::other("Wi-Fi station changed while sharing"));
        }
        let expected = match self.station.watch() {
            Some(watch) => watch.expected(channel, number(station_link(&station)?, FREQ))?,
            None => None,
        };
        check_station(&station, expected)?;
        Ok(station)
    }

    fn check(&self, nl: &Nl80211) -> io::Result<Vec<u8>> {
        let channel = self.channel.lock().unwrap();
        let station = self.check_parent(nl, *channel)?;
        self.check_ap(nl, *channel)?;
        Ok(station)
    }

    fn check_ap(&self, nl: &Nl80211, channel: u8) -> io::Result<()> {
        let info = query(nl, self.ap)?;
        let mhz = number(&info, FREQ);
        let role = number(&info, IFTYPE);
        let same_address = get(&info, MAC) == Some(&self.mac);
        if mhz != Some(frequency(channel))
            && self
                .station
                .watch()
                .is_some_and(|watch| watch.audio_trial())
            && number(&info, WIPHY) == Some(self.phy)
            && role == Some(self.ap_role)
            && same_address
        {
            return Err(super::shared_fallback(
                "the driver did not keep the Xbox channel",
            ));
        }
        if mhz != Some(frequency(channel))
            || number(&info, WIPHY) != Some(self.phy)
            || role != Some(self.ap_role)
            || !same_address
        {
            return Err(io::Error::other(format!(
                "temporary Xbox AP changed or stopped (frequency {mhz:?}, type {role:?}, address unchanged {same_address})"
            )));
        }
        Ok(())
    }

    // Only continue on a real, idle disconnect. Never move the AP to
    // follow a roam, or keep it up on a channel no longer allowed for TX.
    fn keep_ap(&self, verify: impl FnOnce(u32) -> io::Result<Vec<u8>>) -> io::Result<Vec<u8>> {
        let Station::Shared {
            name,
            monitor: Some(monitor),
            watch,
        } = &self.station
        else {
            return Err(super::station_changed());
        };
        let path = Path::new("/sys/class/net").join(name);
        if index(&path)? != self.parent
            || link(&path)? != Link::Disconnected
            || Path::new(crate::power::SLEEP).is_dir()
        {
            return Err(super::station_changed());
        }
        // Subscribe before rechecking the radio. The packet loop sees
        // activation immediately, even during the remaining driver checks.
        watch.start(name)?;
        self.check_watch()?;
        let available = verify(*monitor)?;
        let channel = *self.channel.lock().unwrap();
        if !available.contains(&channel) || link(&path)? != Link::Disconnected {
            return Err(super::station_changed());
        }
        self.check_watch()?;
        Ok(Mode::Independent.scan_order(available, channel))
    }

    fn verified_channels(&self, nl: &Nl80211, monitor: u32) -> io::Result<Vec<u8>> {
        let station = self.check(nl)?;
        let phy = self.monitor_phy(nl, monitor)?;
        let channels = permitted_channels(&phy);
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &channels,
        };
        let available = radio.available(Mode::Independent, self.ap_role);
        if let Some(watch) = self.station.watch()
            && watch.phase() == nm::Phase::Activated
        {
            let xbox = *self.channel.lock().unwrap();
            let wifi = watch.station_channel(xbox);
            // Recheck permissions and concurrency against the new wiphy
            // dump. No retune or change of the running AP role is allowed.
            if !watch.allows(xbox, wifi)
                || !radio.concurrent(self.ap_role)
                || !available.contains(&wifi)
                || !available.contains(&xbox)
                || (wifi != xbox && radio.multi())
            {
                return Err(super::station_changed());
            }
        }
        Ok(available)
    }

    fn monitor_phy(&self, nl: &Nl80211, monitor: u32) -> io::Result<Vec<u8>> {
        let info = query(nl, monitor)?;
        if number(&info, WIPHY) != Some(self.phy) || number(&info, IFTYPE) != Some(MONITOR) {
            return Err(invalid());
        }
        hardware(nl, self.phy)
    }

    fn reception_watch(&self) -> io::Result<health::Watch> {
        let channel = self.station.channel(*self.channel.lock().unwrap());
        health::Watch::new(&format!("xax{}rx", self.phy), frequency(channel))
    }

    // Do not translate a normal roam, a blocked card or a confirmed
    // reception fault into independent operation.
    fn check_reception(
        &self,
        nl: &Nl80211,
        guard: &Guard,
        health: &mut Option<health::Watch>,
        shared: &mut Option<roam::SharedConnection>,
        playing: &mut ScanTiming,
    ) -> io::Result<Vec<u8>> {
        let station = match self.check(nl) {
            Err(change)
                if super::is_station_change(&change)
                    && guard
                        .watch
                        .as_ref()
                        .is_some_and(|w| w.live_channel().is_some())
                    && health.as_ref().is_some_and(|w| !w.suppress_return()) =>
            {
                let scan = self
                    .keep_ap(|monitor| self.verified_channels(nl, monitor))
                    .map_err(|reason| {
                        if !super::is_station_change(&reason) {
                            eprintln!("Cannot keep the controller AP: {reason}");
                        }
                        change
                    })?;
                if let Some(connection) = shared {
                    connection.disconnected()?;
                    *shared = None;
                }
                *health = None;
                let station = self.check(nl)?;
                println!(
                    "Wi-Fi disconnected. Keeping controllers on channel {}.",
                    scan[0]
                );
                guard.transition(Transition::Independent(scan));
                return Ok(station);
            }
            other => other?,
        };
        if let Station::Shared {
            name,
            monitor: Some(monitor),
            watch,
        } = &self.station
            && watch.phase() == nm::Phase::Activated
        {
            let path = Path::new("/sys/class/net").join(name);
            let channel = *self.channel.lock().unwrap();
            if watch.live_channel() != Some(channel)
                || Path::new(crate::power::SLEEP).is_dir()
                || index(&path)? != self.parent
                || link(&path)? != Link::Connected
            {
                return Err(super::station_changed());
            }
            let available = self.verified_channels(nl, *monitor)?;
            // The AP, monitor and all peers stay in place. Only attach
            // station settings after association and IP setup have finished.
            *shared =
                roam::SharedConnection::start(name, self.parent, self.phy, None, &self.preference)?;
            let wifi = watch.station_channel(channel);
            if wifi <= 11
                && let Some(connection) = shared.as_ref()
            {
                let preferred: Vec<_> = available
                    .into_iter()
                    .filter(|&ch| ch >= 36 && watch.allows(channel, ch))
                    .map(|channel| roam::Channel {
                        channel,
                        role: self.ap_role,
                        independent: Some(self.ap_role),
                    })
                    .collect();
                if let Some((selected, _)) = connection.prefer_five(
                    frequency(wifi),
                    &preferred,
                    roam::Search::Handoff(channel),
                    || recent_aps(self.parent),
                ) {
                    watch.moved(selected)?;
                    self.verified_channels(nl, *monitor)?;
                }
            }
            let station = self.check(nl)?;
            *health = Some(self.reception_watch()?);
            watch.resume()?;
            *playing = ScanTiming::default();
            guard.controller_timeout.store(false, Ordering::Relaxed);
            guard.transition(Transition::Shared);
            let wifi = watch.station_channel(channel);
            println!(
                "Wi-Fi connected on channel {wifi}. Keeping controllers on channel {channel}."
            );
            return Ok(station);
        }
        let Some(watch) = health else {
            return Ok(station);
        };
        if watch.stalled(
            self.parent,
            guard.controller_timeout.swap(false, Ordering::Relaxed),
        ) {
            return Err(io::Error::other(super::ReceptionStalled));
        }
        guard.station_rx.store(watch.receiving(), Ordering::Relaxed);
        if let Some(watch) = self.station.watch() {
            let xbox = *self.channel.lock().unwrap();
            if watch.rejoin_when_idle(xbox, |wifi| {
                // Leave pairing and setup alone. A failed read is no
                // reason to tear down a working group owner.
                !guard.playing.load(Ordering::Relaxed)
                    && hardware(nl, self.phy).is_ok_and(|phy| allowed(&phy, wifi))
            }) {
                return Err(super::station_changed());
            }
        }
        if let Some(connection) = shared {
            playing.update(
                guard.playing.load(Ordering::Relaxed),
                guard.passive_quality() == Some(crate::status::ChannelQuality::Degraded),
                |active| connection.set_playing(active),
            );
        }
        Ok(station)
    }

    // A slow network driver must never block input delivery while we check
    // for roaming or interface changes. A separate netlink socket is read-only.
    pub fn guard(
        self,
        mut role: super::Role<'_>,
        saved: Option<saved::Writer>,
        shared: &mut Option<roam::SharedConnection>,
        run: impl FnOnce(&Guard) -> io::Result<()>,
    ) -> io::Result<()> {
        let guard = Guard::new(self.station.watch().cloned());
        let nl = Nl80211::open()?;
        let mut health = if self.station.sharing() {
            Some(self.reception_watch()?)
        } else {
            None
        };
        thread::scope(|scope| {
            // EOF wakes the watcher immediately, including while waiting
            // for a scan notification. Keep netlink off the input thread.
            let (done, rx) = UnixStream::pair()?;
            let guard = &guard;
            let watcher = scope.spawn(move || {
                let mut playing = ScanTiming::default();
                let result = self
                    .watch(&mut role, &rx, guard, saved, shared, |shared| {
                        self.check_reception(&nl, guard, &mut health, shared, &mut playing)
                    })
                    .and_then(|()| self.check_watch());
                if let Some(shared) = shared {
                    shared.session_ended(
                        &result,
                        health.as_ref().is_some_and(health::Watch::suppress_return),
                    );
                }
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
        role: &mut super::Role<'_>,
        rx: &UnixStream,
        guard: &Guard,
        mut saved: Option<saved::Writer>,
        shared: &mut Option<roam::SharedConnection>,
        mut check_reception: impl FnMut(&mut Option<roam::SharedConnection>) -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        use super::Role;
        let mut discovery = crate::watch::Discovery::default();
        let mut scans = nm::OfflineScans::default();
        let defer_scans = matches!(role, Role::Supplement)
            && std::env::var("XAX_WIFI_ALLOW_SCANS").as_deref() != Ok("1");
        let defer_offline = defer_scans && saved.is_some();
        let mut protection = play_scans::Protection::default();
        let mut check_at = Instant::now() + Duration::from_secs(1);
        loop {
            let interval = match role {
                Role::Receiver(Some(_), _) => Duration::from_millis(40),
                Role::Supplement => Duration::from_millis(250),
                Role::Receiver(None, _) | Role::Fixed => Duration::from_secs(1),
            };
            // A separate-channel trial has no profile writer. It still
            // shares the physical radio with the managed station.
            let connection = shared.as_ref().filter(|_| defer_scans);
            let stopped = protection.wait(rx, interval, self, guard, connection)?;
            if let Some(writer) = &mut saved {
                if !self.station.sharing()
                    && let Some(channel) = &mut writer.channel
                {
                    channel.remember(guard.confirmed_channel.load(Ordering::Relaxed));
                }
                if let Some(store) = &writer.audio {
                    let pending = guard.audio.lock().unwrap().take();
                    if let Some(history) = pending
                        && let Err(e) = store.save(history)
                    {
                        eprintln!("Cannot save Wi-Fi audio history: {e}");
                    }
                }
                if guard.check_nearby.swap(false, Ordering::Relaxed) && !self.station.sharing() {
                    let nearby = cached_channels(self.parent);
                    *guard.nearby.lock().unwrap() = nearby;
                }
                if let Some(store) = &writer.timings {
                    let pending = guard.timings.lock().unwrap().take();
                    if let Some(samples) = pending
                        && let Err(error) = store.save(samples)
                    {
                        eprintln!("Could not save Wi-Fi reply timings ({error}).");
                    }
                }
                if let Some(cache) = &mut writer.cache {
                    let observations = std::mem::take(&mut *guard.observations.lock().unwrap());
                    cache.remember(observations);
                }
            }
            if stopped {
                return Ok(());
            }
            match role {
                Role::Receiver(Some(controls), _) => {
                    if controls.poll()? {
                        guard.button.store(true, Ordering::Relaxed);
                    }
                }
                Role::Supplement
                    if discovery
                        .observe(crate::usb::adapters())
                        .is_some_and(|list| crate::watch::dongle_present(&list)) =>
                {
                    println!("Xbox receiver connected. Releasing the computer Wi-Fi card.");
                    return Ok(());
                }
                _ => {}
            }
            // Check an association on the next watcher tick, before
            // scans can derail the handshake. A station reconnect has
            // priority over Ethernet-backed scan deferral.
            if defer_offline
                && !guard.transitioned.load(Ordering::Relaxed)
                && let Station::Shared { name, watch, .. } = &self.station
            {
                scans.update(
                    watch,
                    name,
                    self.parent,
                    self.phy,
                    guard.offline_setup.load(Ordering::Relaxed),
                );
            }
            if Instant::now() < check_at {
                continue;
            }
            // NetworkManager can disconnect the shared station during
            // suspend. Let the session finish powering down its controllers
            // instead of aborting the drain on an expected carrier loss.
            if self.station.sharing() && Path::new(crate::power::SLEEP).is_dir() {
                continue;
            }
            let sharing = self.station.sharing();
            let station = check_reception(shared).inspect_err(|e| {
                // The caller still stops the service. On a later explicit
                // restart, prefer a different legal role on this channel.
                if super::reception_stalled(e)
                    && sharing
                    && !guard.transitioned.load(Ordering::Relaxed)
                    && let Some(cache) = saved.as_mut().and_then(|w| w.cache.as_mut())
                {
                    let channel = *self.channel.lock().unwrap();
                    cache.stall(self.ap_role == P2P_GO, channel);
                }
            })?;
            if !sharing
                && self.station.sharing()
                && let Some(writer) = &mut saved
            {
                writer.history =
                    get(&station, SSID).and_then(|ssid| passive::History::open(writer.radio, ssid));
            }
            if let Some(writer) = &mut saved
                && let Some(network) = &mut writer.history
            {
                if !self.station.sharing() || get(&station, SSID) != Some(network.ssid()) {
                    // A replacement network can use the same primary channel.
                    // Never attribute its measurements to the original network.
                    writer.history = None;
                } else if let Some(quality) = guard.passive_quality() {
                    let channel = *self.channel.lock().unwrap();
                    // Split-channel timing isn't evidence for a future
                    // single-channel session on either frequency.
                    if self.station.channel(channel) == channel {
                        let score = guard
                            .shared_audio
                            .lock()
                            .unwrap()
                            .take()
                            .filter(|&(ch, _)| ch == channel)
                            .map(|(_, score)| score);
                        network.remember(channel, quality, score);
                    }
                }
            }
            check_at = Instant::now() + Duration::from_secs(1);
        }
    }
}

pub(super) enum Transition {
    Independent(Vec<u8>),
    Shared,
}

#[derive(Default)]
pub(super) struct Guard {
    pub watch: Option<Arc<nm::StationWatch>>,
    end: AtomicBool,
    transition: Mutex<Option<Transition>>,
    pub button: AtomicBool,
    pub controller_timeout: AtomicBool,
    pub playing: AtomicBool,
    pub protect_scans: AtomicBool,
    pub offline_setup: AtomicBool,
    pub station_rx: AtomicBool,
    transitioned: AtomicBool,
    pub observations: Mutex<Vec<super::adaptive::Observation>>,
    pub timings: Mutex<Option<Vec<super::profiles::Sample>>>,
    pub audio: Mutex<Option<super::audio_channels::History>>,
    pub shared_audio: Mutex<Option<(u8, passive::Playback)>>,
    pub check_nearby: AtomicBool,
    pub nearby: Mutex<Nearby>,
    pub confirmed_channel: AtomicU8,
    pub quality: AtomicU8,
}

impl Guard {
    pub fn new(watch: Option<Arc<nm::StationWatch>>) -> Self {
        Self {
            watch,
            ..Self::default()
        }
    }

    pub fn transition(&self, next: Transition) {
        self.transitioned.store(true, Ordering::Relaxed);
        self.shared_audio.lock().unwrap().take();
        self.quality.store(0, Ordering::Relaxed);
        self.confirmed_channel.store(0, Ordering::Relaxed);
        *self.transition.lock().unwrap() = Some(next);
    }

    pub fn take_transition(&self) -> Option<Transition> {
        self.transition.lock().unwrap().take()
    }

    pub fn ended(&self) -> bool {
        self.end.load(Ordering::Relaxed)
            || self
                .watch
                .as_ref()
                .is_some_and(|w| w.phase() == nm::Phase::End)
    }

    pub(super) fn passive_quality(&self) -> Option<crate::status::ChannelQuality> {
        use crate::status::ChannelQuality::{Degraded, Stable};
        match self.quality.load(Ordering::Relaxed) {
            value if value == Stable as u8 => Some(Stable),
            value if value == Degraded as u8 => Some(Degraded),
            _ => None,
        }
    }
}

impl Interfaces {
    pub(super) fn diagnostic_links(&self) -> [(String, u32); 2] {
        let phy = self.channels.phy;
        [
            (format!("xax{phy}ap"), self.channels.ap),
            (format!("xax{phy}rx"), self.monitor),
        ]
    }
    #[cfg(test)]
    pub fn pause_nm<'a>(&self, name: &'a str) -> io::Result<super::nm::Pause<'a>> {
        if !matches!(self.channels.station, Station::Exclusive) {
            return Err(io::Error::other("Cannot pause a shared station"));
        }
        self.check()?;
        super::nm::Pause::start(name, self.channels.parent, self.channels.phy)
    }

    pub fn check(&self) -> io::Result<()> {
        self.channels.check(&self.nl).map(drop)
    }

    #[cfg(test)]
    pub(super) fn station(&self, target: Mac, aid: Option<u16>) -> io::Result<()> {
        self.station_with(target, aid, self.policy.delivery)
    }

    pub(super) fn reply_worker(&self) -> io::Result<super::reply_station::Worker> {
        let ap = self.channels.ap;
        let nl = self.nl.independent()?;
        super::reply_station::Worker::start(
            "xax-replies",
            move |(peer, aid): (Mac, Option<u16>)| {
                nl.apply(
                    if aid.is_some() {
                        NEW_STATION
                    } else {
                        DEL_STATION
                    },
                    &station_attrs(ap, peer, aid, ControllerDelivery::DriverUapsd),
                )
            },
        )
    }

    pub(super) fn station_installer(&self) -> io::Result<super::stations::Installer> {
        // Give NEW_STATION its own reply stream. The AP owner continues to
        // submit management frames and match cookies on its original socket.
        let ap = self.channels.ap;
        let nl = self.nl.independent()?;
        super::stations::Installer::start("xax-station", move |(peer, aid)| {
            nl.apply(
                NEW_STATION,
                &station_attrs(ap, peer, Some(aid), ControllerDelivery::DriverUapsd),
            )
        })
    }

    pub(super) fn station_with(
        &self,
        target: Mac,
        aid: Option<u16>,
        delivery: ControllerDelivery,
    ) -> io::Result<()> {
        self.nl.apply(
            if aid.is_some() {
                NEW_STATION
            } else {
                DEL_STATION
            },
            &station_attrs(self.channels.ap, target, aid, delivery),
        )
    }

    // Management replies belong to the AP. Use its normal transmit path
    // with hardware retries on the current channel. A returned cookie means
    // submission only. The monitor or a matching TX status reports delivery.
    pub fn management(&self, frame: &[u8]) -> io::Result<u64> {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.channels.ap);
        attrs.put(FRAME_DATA, frame);
        attrs.put(TX_NO_CCK_RATE, &[]);
        self.nl.submit_frame(&attrs)
    }

    pub fn tune(&self, next: u8, pairing: bool, scan: &[u8]) -> io::Result<Tuned> {
        let mut channel = self.channels.channel.lock().unwrap();
        self.channels.check_parent(&self.nl, *channel)?;
        self.channels.station.can_tune()?;
        self.channels.stop_ap(&self.nl)?;
        let tuned = restart_scan(
            next,
            scan,
            |ch| {
                self.channels.station.can_tune()?;
                self.channels.start_ap(&self.nl, ch, pairing, self.policy)
            },
            || {
                // STOP_AP already succeeded. Recheck the parent, monitor and
                // current restrictions without querying the stopped beacon.
                self.channels.station.can_tune()?;
                let station = self.channels.check_parent(&self.nl, *channel)?;
                let mode = match self.channels.station {
                    Station::Shared { .. } => Mode::Independent,
                    Station::Exclusive => Mode::Dedicated(None),
                };
                let phy = self.channels.monitor_phy(&self.nl, self.monitor)?;
                let radio = Radio {
                    data: &phy,
                    station: &station,
                    channels: &permitted_channels(&phy),
                };
                capabilities::ModeSupport::for_role(radio, mode, self.channels.ap_role).check()?;
                Ok(radio.available(mode, self.channels.ap_role))
            },
        )?;
        self.channels.check_ap(&self.nl, tuned.channel)?;
        *channel = tuned.channel;
        Ok(tuned)
    }

    pub fn pairing(&self, enabled: bool) -> io::Result<()> {
        let channel = *self.channels.channel.lock().unwrap();
        self.nl
            .apply(SET_BEACON, &self.channels.beacon(channel, enabled))
    }

    pub(super) fn stereo_rate(&self, rate: u8) -> io::Result<()> {
        self.nl
            .apply_immediate(SET_BSS, &basic_rate(self.channels.ap, rate))
    }

    pub(super) fn stereo_queue(&self, balanced: bool) -> io::Result<()> {
        self.nl
            .apply_immediate(SET_WIPHY, &voice_queue(self.channels.ap, balanced))
    }
}

fn rate_error(channel: u8, e: io::Error, stop: impl FnOnce() -> io::Result<()>) -> io::Error {
    let error = plan::setup_error("setting Xbox basic rate", Some(channel), e);
    // START_AP succeeded. A failed cleanup must prevent retry.
    if rejection(&error).is_some()
        && let Err(cleanup) = stop()
    {
        return cleanup;
    }
    error
}

pub(super) fn beacon_error(channel: u8, e: io::Error) -> io::Error {
    plan::setup_error(
        &format!("radio rejected Xbox beacon on channel {channel}"),
        Some(channel),
        e,
    )
}

#[derive(Debug)]
pub(super) struct Tuned {
    pub channel: u8,
    pub remaining: Option<Vec<u8>>,
}

// The old AP is down. Only a definite beacon or rate rejection permits
// one more start, on a different channel still legal for this role.
pub(super) fn restart_scan(
    next: u8,
    scan: &[u8],
    mut start: impl FnMut(u8) -> io::Result<()>,
    recheck: impl FnOnce() -> io::Result<Vec<u8>>,
) -> io::Result<Tuned> {
    let refused = match start(next) {
        Ok(()) => {
            return Ok(Tuned {
                channel: next,
                remaining: None,
            });
        }
        Err(e) if !scan.is_empty() && rejection(&e).is_some() => e,
        Err(e) => return Err(e),
    };
    let allowed = recheck()?;
    let index = scan.iter().position(|&ch| ch == next).ok_or_else(invalid)?;
    let Some(&other) = scan[index + 1..]
        .iter()
        .chain(&scan[..index])
        .find(|ch| allowed.contains(ch))
    else {
        return Err(refused);
    };
    eprintln!("{refused}. Trying channel {other}.");
    start(other)?;
    // Never reintroduce a withdrawn channel on a later dwell or restore.
    let remaining = scan
        .iter()
        .copied()
        .filter(|&ch| ch != next && allowed.contains(&ch))
        .collect();
    Ok(Tuned {
        channel: other,
        remaining: Some(remaining),
    })
}

fn basic_rate(ap: u32, rate: u8) -> Attributes {
    let mut rates = Attributes::default();
    rates.number(IFINDEX, ap);
    rates.put(BASIC_RATES, &[rate]);
    rates
}

// NL80211_ATTR_WIPHY_TXQ_PARAMS targets the new Xbox group owner by
// ifindex. Leave the station and all other access categories alone.
fn voice_queue(ap: u32, balanced: bool) -> Attributes {
    // One packet per opportunity and more room for the headset to reply.
    // Restore mac80211's 5 GHz AC_VO defaults when leaving solo playback.
    let (txop, min, max, aifs): (u16, u16, u16, u8) = if balanced {
        (0, 7, 15, 3)
    } else {
        (47, 3, 7, 2)
    };
    let mut voice = Attributes::default();
    voice.put(1, &[0]); // NL80211_TXQ_ATTR_AC = NL80211_AC_VO
    voice.put(2, &txop.to_ne_bytes()); // 32 µs units
    voice.put(3, &min.to_ne_bytes());
    voice.put(4, &max.to_ne_bytes());
    voice.put(5, &[aifs]);
    let mut queues = Attributes::default();
    queues.put(0x8000 | 1, voice.bytes());
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, ap);
    attrs.put(0x8000 | WIPHY_TXQ_PARAMS, queues.bytes());
    attrs
}

impl Channels {
    fn stop_ap(&self, nl: &Nl80211) -> io::Result<()> {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.ap);
        nl.apply(STOP_AP, &attrs)
    }

    fn start_ap(
        &self,
        nl: &Nl80211,
        channel: u8,
        pairing: bool,
        policy: RadioPolicy,
    ) -> io::Result<()> {
        self.check_watch()?;
        let mut attrs = self.beacon(channel, pairing);
        attrs.number(BEACON_INTERVAL, XBOX_BEACON_TU.into());
        attrs.number(DTIM_PERIOD, 1);
        attrs.number(FREQ, frequency(channel));
        attrs.number(WIDTH, 1); // 20 MHz
        attrs.put(SSID, b"Xax");
        attrs.number(HIDDEN_SSID, 1);
        attrs.put(PRIVACY, &[]);
        if policy.fixed_stereo[pairing::band(channel)] {
            attrs.put(CONTROL_PORT_ETHERTYPE, &GIP_PROTOCOL.to_ne_bytes());
        }
        nl.apply(START_AP, &attrs)
            .map_err(|e| beacon_error(channel, e))?;
        // The receiver uses 6 Mb/s as the basic rate on both bands.
        nl.apply(SET_BSS, &basic_rate(self.ap, SETUP_RATE))
            .map_err(|e| rate_error(channel, e, || self.stop_ap(nl)))
    }

    fn beacon(&self, channel: u8, pairing: bool) -> Attributes {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.ap);
        attrs.put(BEACON_HEAD, &wire::beacon_frame(self.mac, channel, pairing));
        attrs
    }
}

// Only on the private Xbox AP. Never install keys or open the controlled port.
fn station_attrs(
    ap: u32,
    target: Mac,
    aid: Option<u16>,
    delivery: ControllerDelivery,
) -> Attributes {
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, ap);
    attrs.put(MAC, &target); // DEL_STATION without MAC would remove every station.
    if let Some(aid) = aid {
        attrs.put(STA_AID, &aid.to_ne_bytes());
        attrs.put(STA_LISTEN_INTERVAL, &1u16.to_ne_bytes());
        attrs.put(STA_SUPPORTED_RATES, &[0x8c, 0x98, 0xb0]); // 6, 12, 24 Mb/s
        attrs.put(STA_CAPABILITY, &0x431u16.to_ne_bytes());
        let mut flags = [0; 8]; // nl80211_sta_flag_update { mask, set }
        const AUTHORIZED: u32 = 1 << 1;
        const WME: u32 = 1 << 3;
        let set = match delivery {
            ControllerDelivery::HostManaged => 0,
            ControllerDelivery::DriverUapsd => {
                // TID 1 polls must release TID 6 commands. Enable all access
                // categories and the shortest service period (two frames).
                let mut wme = Attributes::default();
                wme.put(1, &[0x0f]); // NL80211_STA_WME_UAPSD_QUEUES
                wme.put(2, &[1]); // NL80211_STA_WME_MAX_SP
                attrs.put(STA_WME | 0x8000, wme.bytes());
                WME
            }
        };
        flags[..4].copy_from_slice(&(AUTHORIZED | set).to_ne_bytes());
        flags[4..].copy_from_slice(&set.to_ne_bytes());
        attrs.put(STA_FLAGS2, &flags);
    }
    attrs
}

#[cfg(test)]
mod tests;
