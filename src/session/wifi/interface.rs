//! Use a separate AP for hardware ACKs and timed beacons, and a passive
//! monitor alongside it for Xbox management subtypes and QoS frames.
//! Only a disconnected, dedicated station can be reserved for Xbox use.
mod capabilities;
mod combinations;
mod evidence;
mod health;
#[cfg(test)]
mod isolation;
pub(super) mod powersave;
mod report;
mod suspend;
#[cfg(all(test, xax_wake_lab))]
mod wake_lab;
pub(super) mod wow;

use super::netlink::{self, Attributes, Nl80211, attributes, get, number, values};
use super::{nm, pairing, passive, roam, saved};
use crate::session::ReconnectChannel;
use crate::wire::{self, Mac};
use combinations::{Radio, Sharing};
use std::{
    fs, io,
    path::Path,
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
const FREQ: u16 = 38;
pub(super) const FRAME_DATA: u16 = 51;
const SSID: u16 = 52;
const STA_FLAGS2: u16 = 67;
const PRIVACY: u16 = 70;
const TX_FRAME_TYPES: u16 = 99;
const FRAME_TYPE: u16 = 101;
const WOWLAN_TRIGGERS_SUPPORTED: u16 = 118;
const COMBINATIONS: u16 = 120;
const SOFTWARE: u16 = 121;
const HIDDEN_SSID: u16 = 126;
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

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Mode {
    Dedicated(Option<u8>),
    Receiver { ifindex: u32, resume: Option<u8> },
    Share,
    // Disconnected phase of shared mode. The station stays managed.
    Independent,
}

// Try both bands early instead of crossing nine 5 GHz channels before
// advertising on 2.4 GHz. The kernel still filters every channel.
const CHANNELS: [u8; 12] = [36, 1, 40, 6, 44, 11, 48, 149, 153, 157, 161, 165];

pub(super) fn frequency(channel: u8) -> u32 {
    let base = if channel <= 11 { 2407 } else { 5000 };
    base + 5 * u32::from(channel)
}

pub(super) fn xbox_channel(mhz: u32) -> Option<u8> {
    CHANNELS.into_iter().find(|&ch| frequency(ch) == mhz)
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

fn check_channel(mode: Mode, current: Option<u32>, available: &[u8]) -> io::Result<u8> {
    let preferred = |resume: Option<u8>| {
        available
            .iter()
            .copied()
            .min_by_key(|&ch| (Some(ch) != resume, ch < 36, ch))
            .ok_or_else(|| io::Error::other("no permitted Xbox channel on this adapter"))
    };
    let channel = match (mode, current) {
        (Mode::Receiver { resume, .. }, None) => preferred(resume),
        (Mode::Receiver { .. }, Some(_)) => Err(io::Error::other(
            "Xbox adapter is being used for Wi-Fi. Leave the station disconnected",
        )),
        (Mode::Dedicated(None) | Mode::Independent, None) => preferred(None),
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
            "channel {channel} unavailable for initiating Xbox Wireless on this radio"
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

fn receiver_address(permanent: &str) -> io::Result<Mac> {
    unicast_address(permanent).map(crate::usb::xbox_address)
}

// GET_SCAN reads cfg80211's cache. It never requests a scan.
fn scan_cache(nl: &Nl80211, parent: u32) -> io::Result<Vec<u8>> {
    const GET_SCAN: u8 = 32;
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, parent);
    nl.dump(GET_SCAN, &attrs)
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

fn interface_up(path: &Path) -> io::Result<bool> {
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

fn active_frequency(data: &[u8], path: &Path) -> io::Result<Option<u32>> {
    if number(data, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("select a managed Wi-Fi interface"));
    }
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

fn prefer_channel(scan: &mut [u8], channel: u8) {
    if let Some(index) = scan.iter().position(|&c| c == channel) {
        scan[..=index].rotate_right(1);
    }
}

impl Mode {
    fn generic_card(self, mt7922: bool) -> bool {
        // Retain the measured monitor-only path on both reference radios.
        !mt7922 && !matches!(self, Self::Receiver { .. })
    }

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
            // Shared mode must stay on the station's primary channel, even
            // when the driver advertises multiple channel contexts.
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
            if scan[0] == ch {
                return ReconnectChannel::Confirmed;
            }
        }
        ReconnectChannel::Candidate
    }
}

pub(super) struct Plan {
    nl: Nl80211,
    name: String,
    pub history: Option<passive::History>,
    pub phy: u32,
    pub pairing_support: [pairing::Support; 2],
    parent: u32,
    roam: Option<roam::Target>,
    pub mac: Mac,
    pub scan: Vec<u8>,
    pub mode: Mode,
    pub wake: Option<wow::Trigger>,
    ap_role: u32,
    concurrent: bool,
    pub(super) generic_card: bool,
}

fn mt7922(device: &Path) -> bool {
    device
        .join("driver")
        .read_link()
        .is_ok_and(|p| p.ends_with("mt7921e"))
        && fs::read_to_string(device.join("vendor")).is_ok_and(|id| id.trim() == "0x14c3")
        && fs::read_to_string(device.join("device"))
            .is_ok_and(|id| matches!(id.trim(), "0x0616" | "0x7922"))
}

// A read-only survey is useful even when this radio already has an active
// session. Only turn it into a startable plan after checking the live link.
struct Survey {
    nl: Nl80211,
    phy: u32,
    parent: u32,
    station: Vec<u8>,
    hardware: Vec<u8>,
    mt7922: bool,
    current: Option<u32>,
    channels: Vec<u8>,
}

impl Survey {
    fn read(name: &str, mode: Mode, probe: bool) -> io::Result<Self> {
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
        let driver = fs::read_link(radio.join("device/driver")).ok();
        if let Mode::Receiver { ifindex, .. } = mode
            && (parent != ifindex || !driver.as_ref().is_some_and(|d| d.ends_with("mt76x2u")))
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
        let channels = permitted_channels(&hardware);
        let survey = Self {
            nl,
            phy,
            parent,
            station,
            hardware,
            mt7922: !receiver && mt7922(&radio.join("device")),
            current,
            channels,
        };
        if !receiver || cfg!(xax_wake_lab) {
            let driver = driver
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|s| s.to_str())
                .unwrap_or("unknown driver");
            println!("{name} · phy{phy} · {driver}");
            if probe {
                survey.report(driver, mode);
            }
        }
        survey.support(mode).check()?;
        if !probe && survey.busy(&path, false)? {
            return Err(io::Error::other(
                "another interface is active on this radio",
            ));
        }
        Ok(survey)
    }

    fn busy(&self, path: &Path, report_slots: bool) -> io::Result<bool> {
        let radio = path.join("phy80211");
        // Check only siblings on the selected hardware. A receiver session
        // has no reason to enumerate the computer's other network devices.
        for other in fs::read_dir(radio.join("device/net"))? {
            let p = other?.path();
            if p.file_name() != path.file_name()
                && fs::read_to_string(p.join("phy80211/index"))
                    .is_ok_and(|v| v.trim().parse::<u32>() == Ok(self.phy))
            {
                if fs::read_to_string(p.join("operstate"))?.trim() != "down" {
                    return Ok(true);
                }
                if report_slots && interface_up(&p).unwrap_or(false) {
                    println!(
                        "Another interface is up without carrier and may occupy a radio slot."
                    );
                }
            }
        }
        Ok(false)
    }

    fn plan(self, name: &str, mode: Mode, probe: bool) -> io::Result<Plan> {
        let path = Path::new("/sys/class/net").join(name);
        let support = self.support(mode);
        let radio = self.radio();
        let (nl, phy, parent) = (&self.nl, self.phy, self.parent);
        let (hardware, station, current) = (radio.data, radio.station, self.current);
        let mut ap_role = support.role;
        // Stable per physical radio even if the desktop randomizes the station address.
        let permanent = fs::read_to_string(path.join("phy80211/macaddress"))?;
        let mac = if matches!(mode, Mode::Receiver { .. }) {
            receiver_address(permanent.trim())?
        } else {
            let digest = openssl::sha::sha256(permanent.trim().as_bytes());
            [0x62, 0x45, 0xbd, digest[0], digest[1], digest[2]]
        };
        check_address(mode, station, mac, &path)?;
        if self.mt7922
            && mode == Mode::Share
            && !probe
            && let Some(mhz) = current
            && health::stalled_before_start(nl, parent, mhz)
        {
            eprintln!("MT7922 is already transmitting without reception. Leaving Wi-Fi unchanged.");
            return Err(io::Error::other(super::ReceptionStalled));
        }
        // GET_INTERFACE already supplied the station's binary SSID. Without
        // it we can still measure this session, but cannot reuse observations.
        let history = get(station, SSID)
            .filter(|_| mode == Mode::Share && !probe)
            .and_then(|ssid| passive::History::open(mac, ssid));
        let from_6ghz = current.filter(|mhz| mode == Mode::Share && (5925..=7125).contains(mhz));
        if mode == Mode::Share && from_6ghz.is_none() {
            ap_role = support.shared_role(radio, || health::station_interval(nl, parent))?;
            if ap_role != support.role {
                println!("The Wi-Fi beacon interval rules out AP mode. Using P2P-GO.");
            }
        }
        let roam = if let Some(mhz) = from_6ghz {
            support.combination.check(station, || None)?;
            let choices = capabilities::ModeSupport::roam_channels(radio, self.mt7922);
            let target = roam::Target::find(name, parent, mhz, &choices, !probe, history.as_ref())?;
            ap_role = target.role;
            if probe {
                println!(
                    "Sharing would roam from 6 GHz to 5 GHz on this network. Wi-Fi is unchanged."
                );
            }
            Some(target)
        } else {
            None
        };
        if ap_role == P2P_GO {
            println!("Sharing with a Wi-Fi Direct group owner.");
        }
        let channels = radio.available(mode, ap_role);
        let channel = match &roam {
            Some(target) => target.channel,
            None => check_channel(mode, current, &channels)?,
        };
        let scan = mode.scan_order(channels, channel);
        let concurrent = mode.is_shared() && radio.concurrent(ap_role);
        let pairing_support = pairing::Support::select(
            mode,
            capabilities::basic_rates(hardware),
            capabilities::station_tx(hardware),
        );
        Ok(Plan {
            nl: self.nl,
            name: name.to_owned(),
            history,
            phy,
            pairing_support,
            parent,
            roam,
            mac,
            scan,
            mode,
            wake: None,
            ap_role,
            concurrent,
            generic_card: mode.generic_card(self.mt7922),
        })
    }
}

pub(super) fn probe(name: &str, mode: Mode) -> io::Result<()> {
    let survey = Survey::read(name, mode, true)?;
    let path = Path::new("/sys/class/net").join(name);
    let generic = mode.generic_card(survey.mt7922);
    if link(&path)? == Link::Blocked {
        println!("Radio blocked. Xax leaves the radio switch unchanged.");
    } else if survey.busy(&path, generic)? {
        println!("Radio already in use. Stop the active session before testing.");
    } else if mode == Mode::Dedicated(None) && survey.current.is_some() {
        println!(
            "Wi-Fi connected. Check the active channel with --share or use a disconnected card."
        );
    } else {
        // IFF_UP can consume a hardware slot even when operstate is down.
        // The kernel decides admission. Never lower a managed interface.
        if generic
            && matches!(mode, Mode::Dedicated(_))
            && survey.current.is_none()
            && interface_up(&path).unwrap_or(false)
        {
            let radio = survey.radio();
            let reason = if radio.support(Mode::Independent, AP, 1) == Sharing::Unsupported {
                "no advertised slot for it alongside the AP and monitor"
            } else {
                "it may still occupy a radio slot"
            };
            println!("Disconnected station is up · {reason}.");
        }
        let mode = if mode == Mode::Share && survey.current.is_none() {
            Mode::Independent
        } else {
            mode
        };
        let plan = survey.plan(name, mode, true)?;
        println!(
            "Channel {} is available. Use test-radio to check the card.",
            plan.scan[0]
        );
    }
    Ok(())
}

pub(super) fn report(name: &str) -> io::Result<()> {
    // No station changes, scan requests, profile access or admission checks.
    // A card that cannot start is precisely when this report is useful.
    computer(name, Mode::Dedicated(None))?;
    let path = Path::new("/sys/class/net").join(name);
    let parent = index(&path)?;
    let nl = Nl80211::open()?;
    let station = query(&nl, parent)?;
    if number(&station, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("select a managed Wi-Fi interface"));
    }
    let phy = number(&station, WIPHY).ok_or_else(invalid)?;
    let data = hardware(&nl, phy)?;
    let radio = Radio {
        data: &data,
        station: &station,
        channels: &permitted_channels(&data),
    };
    let device = path.join("phy80211/device").canonicalize()?;
    let capabilities = report::build(radio, &device, mt7922(&device));
    if index(&path)? != parent
        || fs::read_to_string(path.join("phy80211/index"))?.trim() != phy.to_string()
    {
        return Err(super::station_changed());
    }
    println!("{capabilities}");
    Ok(())
}

impl Plan {
    pub fn inspect(name: &str, mode: Mode, cache_only: bool) -> io::Result<Self> {
        Survey::read(name, mode, false)?.plan(name, mode, cache_only)
    }

    // Resolve eligibility before asking the network manager for any scans.
    // Automatic switching keeps normal play on an ineligible card.
    pub fn with_wake(name: &str, mode: Mode, automatic: bool) -> io::Result<Self> {
        let survey = Survey::read(name, mode, false)?;
        let wake = match survey.request_wake(mode) {
            Ok(trigger) => Some(trigger),
            Err(e) if automatic => {
                eprintln!("Wi-Fi wake unavailable on {name}: {e}. Using normal suspend.");
                None
            }
            Err(e) => return Err(e),
        };
        let mut plan = survey.plan(name, mode, false)?;
        if wake.is_some() && plan.ap_role != AP {
            return Err(super::station_changed());
        }
        plan.wake = wake;
        Ok(plan)
    }

    // Reserve the saved Xbox identity and validate its bonds before touching
    // Wi-Fi. The caller keeps the shared connection guard until both interfaces are gone.
    pub fn prepare_share(&mut self, name: &str) -> io::Result<Option<roam::SharedConnection>> {
        if self.mode.is_shared() {
            // A dongle handoff may have left a pending station cleanup.
            roam::restore_service(name)?;
        }
        if self.mode != Mode::Share {
            return Ok(None);
        }
        let Some(target) = self.roam.take() else {
            return roam::SharedConnection::start(name, self.parent, self.phy, None);
        };
        let guard = roam::SharedConnection::start(name, self.parent, self.phy, Some(target))?;
        let channel = self.scan[0];
        let station = query(&self.nl, self.parent)?;
        check_station(&station, Some(frequency(channel)))?;
        let phy = hardware(&self.nl, self.phy)?;
        if !allowed(&phy, channel) {
            return Err(io::Error::other(
                "Wi-Fi channel is no longer permitted for Xbox Wireless",
            ));
        }
        // Recheck the chosen role against current capabilities and the
        // destination BSS before creating either temporary interface.
        let channels = permitted_channels(&phy);
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &channels,
        };
        let support = capabilities::ModeSupport::for_role(radio, self.mode, self.ap_role);
        support.check()?;
        let role =
            support.shared_role(radio, || health::station_interval(&self.nl, self.parent))?;
        if role != self.ap_role {
            println!("The new Wi-Fi beacon interval rules out AP mode. Using P2P-GO.");
            self.ap_role = role;
        }
        self.concurrent = radio.concurrent(role);
        Ok(guard)
    }

    pub fn use_saved(&mut self, mac: Mac) -> io::Result<()> {
        if station_uses(&query(&self.nl, self.parent)?, mac)? {
            return Err(io::Error::other("Wi-Fi address conflict"));
        }
        self.mac = mac;
        Ok(())
    }

    fn create(&self, role: u32, name: &str, mac: Option<&Mac>) -> io::Result<u32> {
        self.create_with_monitor_flags(role, name, mac, &[])
    }

    #[cfg(test)]
    pub(super) fn observer_address(&self, idx: u32) -> io::Result<Mac> {
        let info = query(&self.nl, idx)?;
        if number(&info, WIPHY) != Some(self.phy) || number(&info, IFTYPE) != Some(MONITOR) {
            return Err(invalid());
        }
        let mac: Mac = get(&info, MAC)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        if mac == [0; 6] || mac[0] & 1 != 0 {
            return Err(invalid());
        }
        Ok(mac)
    }

    #[cfg(test)]
    pub(super) fn is_go(&self) -> bool {
        self.ap_role == P2P_GO
    }

    #[cfg(test)]
    pub(super) fn conventional_ap(&mut self) -> io::Result<()> {
        let phy = hardware(&self.nl, self.phy)?;
        if mt7922(&Path::new("/sys/class/ieee80211").join(format!("phy{}/device", self.phy))) {
            return Err(io::Error::other(
                "conventional AP sharing can freeze MT7922 reception",
            ));
        }
        let station = query(&self.nl, self.parent)?;
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &self.scan,
        };
        let support = capabilities::ModeSupport::for_role(radio, Mode::Share, AP);
        support.check()?;
        support
            .combination
            .check(&station, || health::station_interval(&self.nl, self.parent))?;
        self.ap_role = AP;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn passive_monitor(&self, channel: u8) -> io::Result<u32> {
        const SET_CHANNEL: u8 = 65;
        let shared = self.mode == Mode::Share;
        if !(shared || matches!(self.mode, Mode::Receiver { .. })) || self.scan[0] != channel {
            return Err(io::Error::other("observer cannot use the trial channel"));
        }
        check_station(
            &query(&self.nl, self.parent)?,
            shared.then_some(frequency(channel)),
        )?;
        let mut flags = Attributes::default();
        flags.put(3, &[]); // CONTROL, including ACKs
        flags.put(4, &[]); // OTHER_BSS, no ACTIVE flag
        let idx = self.create_with_monitor_flags(
            MONITOR,
            &format!("xax{}rx", self.phy),
            None,
            flags.bytes(),
        )?;
        // A connected observer follows the station. Never retune it.
        if !shared {
            let mut attrs = Attributes::default();
            attrs.number(IFINDEX, idx);
            attrs.number(FREQ, frequency(channel));
            attrs.number(WIDTH, 1); // 20 MHz
            self.nl.apply(SET_CHANNEL, &attrs)?;
        }
        let info = query(&self.nl, idx)?;
        if number(&info, FREQ).is_some_and(|freq| freq != frequency(channel)) {
            return Err(io::Error::other("observer tuned to the wrong channel"));
        }
        Ok(idx)
    }

    fn create_with_monitor_flags(
        &self,
        role: u32,
        name: &str,
        mac: Option<&Mac>,
        flags: &[u8],
    ) -> io::Result<u32> {
        let mut attrs = Attributes::default();
        attrs.number(WIPHY, self.phy);
        attrs.number(IFTYPE, role);
        attrs.put(IFNAME, format!("{name}\0").as_bytes());
        // Closing this socket also removes both interfaces on errors and SIGKILL.
        attrs.put(SOCKET_OWNER, &[]);
        if role == MONITOR {
            // mac80211 defaults to OTHER_BSS and CONTROL. Keep the physical
            // radio's BSSID filtering enabled and leave ACKs to the AP.
            attrs.put(MONITOR_FLAGS, flags);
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
        if matches!(role, AP | P2P_GO) && !matches!(self.mode, Mode::Receiver { .. }) {
            super::nm::claim_ap(name, idx, role == P2P_GO)?;
            if number(&query(&self.nl, idx)?, IFTYPE) != Some(role) {
                let mut attrs = Attributes::default();
                attrs.number(IFINDEX, idx);
                attrs.number(IFTYPE, role);
                self.nl.apply(SET_INTERFACE, &attrs)?;
            }
        }
        let info = query(&self.nl, idx)?;
        let change = mac.filter(|addr| get(&info, MAC) != Some(addr.as_slice()));
        if matches!(role, AP | P2P_GO) {
            netlink::suppress_ap_addrgen(idx)?;
        }
        netlink::set_link(idx, true, change)?;
        let info = query(&self.nl, idx)?;
        if number(&info, IFTYPE) != Some(role)
            || number(&info, WIPHY) != Some(self.phy)
            || mac.is_some_and(|addr| get(&info, MAC) != Some(addr))
        {
            return Err(io::Error::other(
                "driver did not accept the controller interface address",
            ));
        }
        Ok(idx)
    }

    pub fn start(mut self) -> io::Result<Interfaces> {
        let channel = self.scan[0];
        let monitor_name = format!("xax{}rx", self.phy);
        let watch = nm::StationWatch::new(self.concurrent);
        if self.mode == Mode::Independent {
            watch.start(&self.name)?;
            watch.check()?;
            println!("Wi-Fi disconnected. Serving controllers independently until Wi-Fi connects.");
        }
        if !matches!(self.mode, Mode::Receiver { .. }) {
            // During profile reservation the station may roam or reconnect.
            // Recheck before even creating a conventional AP on an idle card.
            let station = query(&self.nl, self.parent)?;
            if number(&station, WIPHY) != Some(self.phy) {
                return Err(invalid());
            }
            let expected = (self.mode == Mode::Share).then(|| frequency(channel));
            check_station(&station, expected)?;
            if station_uses(&station, self.mac)? {
                return Err(io::Error::other("Wi-Fi address conflict during startup"));
            }
        }
        if self.generic_card {
            self.nl.setup_diagnostics(true);
        }
        let ap = self
            .create(self.ap_role, &format!("xax{}ap", self.phy), Some(&self.mac))
            .map_err(|e| io::Error::other(format!("cannot add temporary Xbox AP: {e}")))?;
        let monitor = self
            .create(MONITOR, &monitor_name, None)
            .map_err(|e| io::Error::other(format!("cannot add companion monitor: {e}")))?;
        let station = if self.mode.is_shared() {
            Station::shared(self.name, Some(monitor), watch)
        } else {
            Station::Exclusive
        };
        let channels = Channels {
            parent: self.parent,
            phy: self.phy,
            station,
            ap,
            ap_role: self.ap_role,
            mac: self.mac,
            channel: Arc::new(Mutex::new(self.scan[0])),
        };
        channels.check_parent(&self.nl, self.scan[0])?;
        let mut interfaces = Interfaces {
            generic_card: self.generic_card,
            feedback: if self.generic_card {
                super::feedback::Listener::open(&self.nl, self.phy, ap, self.mac)
                    .inspect_err(|e| {
                        eprintln!("Optional nl80211 management TX status unavailable ({e})")
                    })
                    .ok()
            } else {
                None
            },
            nl: self.nl,
            channels,
            monitor,
        };
        interfaces
            .channels
            .start_ap(&interfaces.nl, channel, false)?;
        interfaces.check()?;
        if self.generic_card {
            interfaces.nl.setup_diagnostics(false);
            let role = if self.ap_role == P2P_GO {
                "P2P-GO"
            } else {
                "AP"
            };
            let status = if interfaces.feedback.is_some() {
                "monitor and nl80211"
            } else {
                "monitor only"
            };
            println!(
                "Channel {channel} · {role} and monitor active · listening for TX status via {status}"
            );
        }
        Ok(interfaces)
    }
}

pub(super) struct Interfaces {
    pub generic_card: bool,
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
    ap: u32,
    ap_role: u32,
    mac: Mac,
    // Serialize AP restarts with the off-thread health check only.
    channel: Arc<Mutex<u8>>,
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
        let expected = match self.station.watch().map(|w| w.phase()) {
            None | Some(nm::Phase::Idle) => None,
            Some(nm::Phase::Connecting) if number(station_link(&station)?, FREQ).is_none() => None,
            Some(nm::Phase::End) => return Err(super::station_changed()),
            _ => Some(frequency(channel)),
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
        let info = query(nl, monitor)?;
        if number(&info, WIPHY) != Some(self.phy) || number(&info, IFTYPE) != Some(MONITOR) {
            return Err(invalid());
        }
        let phy = hardware(nl, self.phy)?;
        let channels = permitted_channels(&phy);
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &channels,
        };
        if self
            .station
            .watch()
            .is_some_and(|w| w.phase() == nm::Phase::Activated)
            && !radio.concurrent(self.ap_role)
        {
            return Err(super::station_changed());
        }
        Ok(radio.available(Mode::Independent, self.ap_role))
    }

    fn reception_watch(&self) -> io::Result<health::Watch> {
        let channel = *self.channel.lock().unwrap();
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
        playing: &mut bool,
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
                || !self.verified_channels(nl, *monitor)?.contains(&channel)
            {
                return Err(super::station_changed());
            }
            // The AP, monitor and all peers stay in place. Only attach
            // station settings after association and IP setup have finished.
            *health = Some(self.reception_watch()?);
            *shared = roam::SharedConnection::start(name, self.parent, self.phy, None)?;
            let station = self.check(nl)?;
            watch.resume()?;
            *playing = false;
            guard.controller_timeout.store(false, Ordering::Relaxed);
            guard.transition(Transition::Shared);
            println!("Wi-Fi reconnected. Keeping controllers on channel {channel}.");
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
        let active = guard.playing.load(Ordering::Relaxed);
        if active != *playing {
            *playing = active;
            if let Some(connection) = shared
                && let Err(e) = connection.set_playing(active)
            {
                eprintln!("Cannot update Wi-Fi background scan timing: {e}");
            }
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
            let (done, rx) = mpsc::channel::<()>();
            let guard = &guard;
            let watcher = scope.spawn(move || {
                let mut playing = false;
                let result = self
                    .watch(&mut role, &rx, guard, saved, || {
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
        rx: &mpsc::Receiver<()>,
        guard: &Guard,
        mut saved: Option<saved::Writer>,
        mut check_reception: impl FnMut() -> io::Result<Vec<u8>>,
    ) -> io::Result<()> {
        use super::Role;
        let mut discovery = crate::watch::Discovery::default();
        let mut check_at = Instant::now() + Duration::from_secs(1);
        loop {
            let interval = match role {
                Role::Receiver(Some(_), _) => Duration::from_millis(40),
                Role::Supplement => Duration::from_millis(250),
                Role::Receiver(None, _) | Role::Fixed => Duration::from_secs(1),
            };
            let event = rx.recv_timeout(interval);
            if !self.station.sharing()
                && let Some(writer) = &mut saved
            {
                writer
                    .channel
                    .remember(guard.confirmed_channel.load(Ordering::Relaxed));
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
            let station = check_reception()?;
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
                    network.remember(channel, quality);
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
    pub fn pause_nm<'a>(&self, name: &'a str) -> io::Result<super::nm::Pause<'a>> {
        if !matches!(self.channels.station, Station::Exclusive) {
            return Err(io::Error::other("Cannot pause a shared station"));
        }
        self.check()?;
        super::nm::Pause::start(name, self.channels.parent)
    }

    pub fn check(&self) -> io::Result<()> {
        self.channels.check(&self.nl).map(drop)
    }

    pub(super) fn pairing_station(&self, target: Mac, add: bool) -> io::Result<()> {
        if add {
            return self.add_station(target, 1);
        }
        self.nl
            .apply(DEL_STATION, &station_attrs(self.channels.ap, target, None))
    }

    pub(super) fn add_station(&self, target: Mac, aid: u16) -> io::Result<()> {
        self.nl.apply(
            NEW_STATION,
            &station_attrs(self.channels.ap, target, Some(aid)),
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

    pub fn tune(&self, next: u8, pairing: bool) -> io::Result<()> {
        let mut channel = self.channels.channel.lock().unwrap();
        self.channels.check_parent(&self.nl, *channel)?;
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.channels.ap);
        self.channels.station.can_tune()?;
        self.nl.apply(STOP_AP, &attrs)?;
        self.channels.station.can_tune()?;
        self.channels.start_ap(&self.nl, next, pairing)?;
        // A scan stop starts only once the driver reports the requested AP.
        self.channels.check_ap(&self.nl, next)?;
        *channel = next;
        Ok(())
    }

    pub fn pairing(&self, enabled: bool) -> io::Result<()> {
        let channel = *self.channels.channel.lock().unwrap();
        self.channels.beacon(&self.nl, channel, enabled, false)
    }
}

impl Channels {
    fn start_ap(&self, nl: &Nl80211, channel: u8, pairing: bool) -> io::Result<()> {
        self.check_watch()?;
        self.beacon(nl, channel, pairing, true).map_err(|e| {
            io::Error::other(format!(
                "radio rejected Xbox beacon on channel {channel}: {e}"
            ))
        })?;
        // The receiver uses 6 Mb/s as the basic rate on both bands.
        let mut rates = Attributes::default();
        rates.number(IFINDEX, self.ap);
        rates.put(BASIC_RATES, &[12]);
        nl.apply(SET_BSS, &rates)
            .map_err(|e| io::Error::other(format!("setting Xbox basic rate: {e}")))
    }

    fn beacon(&self, nl: &Nl80211, channel: u8, pairing: bool, start: bool) -> io::Result<()> {
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, self.ap);
        attrs.put(BEACON_HEAD, &wire::beacon_frame(self.mac, channel, pairing));
        if start {
            attrs.number(BEACON_INTERVAL, XBOX_BEACON_TU.into());
            attrs.number(DTIM_PERIOD, 1);
            attrs.number(FREQ, frequency(channel));
            attrs.number(WIDTH, 1); // 20 MHz
            attrs.put(SSID, b"Xax");
            attrs.number(HIDDEN_SSID, 1);
            attrs.put(PRIVACY, &[]);
        }
        nl.apply(if start { START_AP } else { SET_BEACON }, &attrs)
    }
}

// Only on the private Xbox AP. One invitation can own AID 1. No keys
// or station attributes are ever applied to the managed interface.
fn station_attrs(ap: u32, target: Mac, aid: Option<u16>) -> Attributes {
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, ap);
    attrs.put(MAC, &target); // DEL_STATION without MAC would remove every station.
    if let Some(aid) = aid {
        attrs.put(STA_AID, &aid.to_ne_bytes());
        attrs.put(STA_LISTEN_INTERVAL, &1u16.to_ne_bytes());
        attrs.put(STA_SUPPORTED_RATES, &[0x8c, 0x98, 0xb0]); // 6, 12, 24 Mb/s
        attrs.put(STA_CAPABILITY, &0x431u16.to_ne_bytes());
        let mut flags = [0; 8]; // nl80211_sta_flag_update { mask, set }
        // Clear AUTHORIZED, leaving the controlled port closed.
        flags[..4].copy_from_slice(&(1u32 << 1).to_ne_bytes());
        attrs.put(STA_FLAGS2, &flags);
    }
    attrs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the private NetworkManager bus and station in tests/wifi-toggle.sh"]
    fn live_ap_yields_to_activation() -> io::Result<()> {
        assert_eq!(std::env::var("XAX_TEST_PRIVATE_NM").as_deref(), Ok("1"));
        let station = Path::new("/sys/class/net/wl-card");
        let radio = || Channels {
            parent: 23,
            phy: 5,
            station: Station::shared("wl-card".into(), Some(25), nm::StationWatch::new(true)),
            ap: 24,
            ap_role: P2P_GO,
            mac: [2; 6],
            channel: Arc::new(Mutex::new(161)),
        };
        fs::write("/tmp/nm-state", "30")?;
        assert!(radio().keep_ap(|_| unreachable!()).is_err());
        fs::write("/tmp/startup", "started")?;
        fs::write(station.join("carrier"), "1")?;
        assert!(radio().keep_ap(|_| unreachable!()).is_err());
        fs::write(station.join("carrier"), "0")?;
        // The AP must still exist and its current channel must remain legal.
        assert!(radio().keep_ap(|_| Err(invalid())).is_err());
        assert!(radio().keep_ap(|_| Ok(vec![36, 1])).is_err());
        let channels = radio();
        let guard = Guard::new(channels.station.watch().cloned());
        assert!(channels.station.sharing());
        assert!(channels.station.can_tune().is_err());
        let scan = channels.keep_ap(|monitor| {
            assert_eq!(monitor, 25);
            assert!(channels.station.can_tune().is_ok());
            Ok(vec![36, 1, 161])
        })?;
        assert_eq!(scan, [161, 36, 1]);
        assert!(!guard.ended());
        fs::write("/tmp/activate", "")?;
        let limit = Instant::now() + Duration::from_secs(2);
        while !guard.ended() && Instant::now() < limit {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(guard.ended());
        assert!(
            channels
                .check_watch()
                .as_ref()
                .is_err_and(super::super::is_station_change)
        );
        assert_eq!(link(station)?, Link::Disconnected);
        assert!(radio().keep_ap(|_| unreachable!()).is_err());
        Ok(())
    }

    #[test]
    fn pairing_station_keeps_the_port_closed_and_deletes_only_one_peer() {
        let peer = [2, 1, 2, 3, 4, 5];
        for aid in [Some(1), Some(8), None] {
            let attrs = station_attrs(73, peer, aid);
            let data = attrs.bytes();
            assert_eq!(number(data, IFINDEX), Some(73));
            assert_eq!(get(data, MAC), Some(peer.as_slice()));
            if let Some(id) = aid {
                assert_eq!(get(data, STA_AID), Some(id.to_ne_bytes().as_slice()));
                let flags = get(data, STA_FLAGS2).unwrap();
                assert_eq!(&flags[..4], &2u32.to_ne_bytes());
                assert_eq!(&flags[4..], &[0; 4]);
                assert_eq!(attributes(data).count(), 7);
            } else {
                assert_eq!(attributes(data).count(), 2);
            }
        }
    }

    #[test]
    fn cache_health_needs_the_associated_peer_on_the_expected_frequency() {
        let mut results = Attributes::default();
        let mac = [2; 6];
        for (addr, mhz, status, age) in [
            (mac, 5805, 0, 1),
            ([4; 6], 5805, 1, 2),
            (mac, 6135, 1, 3),
            (mac, 5805, 1, 8412),
        ] {
            let mut row = Attributes::default();
            row.put(1, &addr);
            row.number(2, mhz);
            row.number(9, status);
            row.number(10, age);
            results.put(47 | 0x8000, row.bytes());
        }
        assert_eq!(last_seen_ms(results.bytes(), &mac, 5805, true), Some(8412));
        assert_eq!(last_seen_ms(results.bytes(), &mac, 5220, true), None);
        assert_eq!(last_seen_ms(results.bytes(), &mac, 5805, false), Some(1));
    }

    #[test]
    fn mt7922_guard_matches_only_the_affected_pci_devices() -> io::Result<()> {
        let path = std::env::temp_dir().join(format!("xax-card-{}", std::process::id()));
        fs::create_dir(&path)?;
        std::os::unix::fs::symlink("../../drivers/mt7921e", path.join("driver"))?;
        for (vendor, card, guarded) in [
            ("0x14c3", "0x0616", true),
            ("0x14c3", "0x7922", true),
            ("0x14c3", "0x7961", false),
            ("0x1234", "0x0616", false),
        ] {
            fs::write(path.join("vendor"), format!("{vendor}\n"))?;
            fs::write(path.join("device"), format!("{card}\n"))?;
            assert_eq!(mt7922(&path), guarded);
        }
        fs::remove_dir_all(path)
    }

    #[test]
    fn roam_interval_comes_only_from_the_freshest_matching_bss() {
        let mac = [2; 6];
        let mut rows = Attributes::default();
        let add = |rows: &mut Attributes, addr: Mac, freq, age, intervals: &[u16]| {
            let mut row = Attributes::default();
            row.put(1, &addr);
            row.number(2, freq);
            row.number(10, age);
            for tu in intervals {
                row.put(4, &tu.to_ne_bytes());
            }
            rows.put(47, row.bytes());
        };
        let read = |rows: &Attributes| seen_recently(rows.bytes(), &mac, 5220);
        add(&mut rows, mac, 5220, 25_000, &[150]);
        add(&mut rows, mac, 5180, 1, &[160]);
        add(&mut rows, [4; 6], 5220, 1, &[170]);
        assert!(read(&rows).is_none());
        add(&mut rows, mac, 5220, 20, &[102]);
        add(&mut rows, mac, 5220, 25, &[100]);
        assert_eq!(read(&rows).unwrap().interval, Some(102));
        add(&mut rows, mac, 5220, 20, &[100]);
        assert_eq!(read(&rows).unwrap().interval, None);
        for (age, values) in [(17, &[0][..]), (13, &[]), (12, &[100, 100])] {
            add(&mut rows, mac, 5220, age, values);
            assert_eq!(read(&rows).unwrap().interval, None);
        }
    }

    #[test]
    fn a_cached_name_is_insufficient_for_a_return_roam() {
        let mac = unicast_address("02:00:00:00:11:AB").unwrap();
        let mut results = Attributes::default();
        let add = |rows: &mut Attributes, addr: Mac, freq: u32, age: Option<u32>| {
            let mut bss = Attributes::default();
            bss.put(1, &addr);
            bss.number(2, freq);
            if let Some(ms) = age {
                bss.number(10, ms);
            }
            rows.put(47 | 0x8000, bss.bytes());
        };
        add(&mut results, mac, 6135, None);
        add(&mut results, mac, 6135, Some(25_000));
        add(&mut results, mac, 6135, Some(31_050));
        add(&mut results, [4; 6], 6135, Some(1));
        add(&mut results, mac, 5805, Some(5));
        assert!(seen_recently(results.bytes(), &mac, 6135).is_none());
        add(&mut results, mac, 6135, Some(24_999));
        assert!(seen_recently(results.bytes(), &mac, 6135).is_some());
    }

    #[test]
    fn receivers_and_disconnected_cards_scan_only_permitted_channels() {
        let allowed = CHANNELS
            .into_iter()
            .filter(|c| [1, 11, 36, 44, 161].contains(c))
            .collect::<Vec<_>>();
        let receiver = Mode::Receiver {
            ifindex: 9,
            resume: None,
        };
        for mode in [receiver, Mode::Dedicated(None), Mode::Independent] {
            assert_eq!(check_channel(mode, None, &allowed).unwrap(), 36);
            assert!(check_channel(mode, Some(frequency(44)), &allowed).is_err());
            assert_eq!(mode.scan_order(allowed.clone(), 36), [36, 1, 44, 11, 161]);
        }
        for mode in [Mode::Share, Mode::Dedicated(Some(44))] {
            let current = (mode == Mode::Share).then_some(frequency(44));
            assert!(check_channel(mode, current, &[1, 36]).is_err());
            let first = check_channel(mode, current, &allowed).unwrap();
            assert_eq!(mode.scan_order(allowed.clone(), first), [44]);
        }
    }

    #[test]
    fn dedicated_card_uses_a_permitted_receiver_hint_or_prefers_five_ghz() -> io::Result<()> {
        let mode = Mode::Dedicated(None);
        for (available, saved, expected) in [
            (vec![36, 1, 40, 11], None, vec![36, 1, 40, 11]),
            (vec![36, 1, 40, 11], Some(11), vec![11, 36, 1, 40]),
            (vec![1, 40, 11], Some(36), vec![40, 1, 11]),
            (vec![1, 40, 11], Some(52), vec![40, 1, 11]),
            (vec![6, 11], None, vec![6, 11]),
        ] {
            let first = check_channel(mode, None, &available)?;
            let mut scan = mode.scan_order(available, first);
            mode.prefer_saved(&mut scan, saved);
            assert_eq!(scan, expected);
        }
        assert!(check_channel(mode, None, &[]).is_err());
        assert!(check_channel(mode, Some(5180), &CHANNELS).is_err());
        Ok(())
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
            let mut scan = mode.scan_order(CHANNELS.to_vec(), first);
            assert_eq!(mode.prefer_saved(&mut scan, saved), first_channel);
            assert_eq!(scan[0], expected);
            assert!(CHANNELS.iter().all(|c| scan.contains(c)));
            assert_eq!(scan.len(), CHANNELS.len());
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
        assert!(check(Mode::Dedicated(Some(36))).is_err());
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
    fn one_mlo_link_uses_its_channel_width_and_both_station_addresses() -> io::Result<()> {
        let dir = std::env::temp_dir().join(format!("xax-mlo-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("carrier"), "1\n")?;
        let mld = [2; 6];
        let address = [4; 6];
        let station = |width| {
            let mut link = Attributes::default();
            link.put(MLO_LINK_ID, &[3]);
            link.put(MAC, &address);
            link.number(FREQ, frequency(161));
            link.number(WIDTH, width);
            let mut links = Attributes::default();
            links.put(0x8004, link.bytes());
            let mut station = Attributes::default();
            station.number(IFTYPE, STATION);
            station.put(MAC, &mld);
            station.put(0x8000 | MLO_LINKS, links.bytes());
            station
        };
        let wide = station(3);
        let expected = Some(frequency(161));
        assert_eq!(active_frequency(wide.bytes(), &dir)?, expected);
        check_station(wide.bytes(), expected)?;
        assert!(check_station(wide.bytes(), None).is_err());
        assert!(check_station(wide.bytes(), Some(frequency(36))).is_err());
        assert!(check_station(station(6).bytes(), expected).is_err());
        for mac in [mld, address] {
            assert!(check_address(Mode::Share, wide.bytes(), mac, &dir).is_err());
        }
        check_address(Mode::Share, wide.bytes(), [6; 6], &dir)?;
        fs::write(dir.join("carrier"), "0\n")?;
        assert!(active_frequency(wide.bytes(), &dir).is_err());
        fs::remove_dir_all(dir)
    }

    #[test]
    fn ambiguous_mlo_reports_are_neither_idle_nor_safe_to_share() {
        let mut link = Attributes::default();
        link.put(MLO_LINK_ID, &[0]);
        link.put(MAC, &[2; 6]);
        link.number(FREQ, frequency(36));
        link.number(WIDTH, 1);
        let nested = |index, link: &[u8]| {
            let mut list = Attributes::default();
            list.put(index, link);
            list
        };
        let list = nested(1, link.bytes());
        let reject = |links: &[u8], extra: &[(u16, u32)]| {
            let mut station = Attributes::default();
            station.number(IFTYPE, STATION);
            for &(id, value) in extra {
                station.number(id, value);
            }
            station.put(MLO_LINKS, links);
            assert!(check_station(station.bytes(), None).is_err());
            assert!(check_station(station.bytes(), Some(frequency(36))).is_err());
        };
        for n in 0..list.bytes().len() {
            reject(&list.bytes()[..n], &[]);
        }
        reject(list.bytes(), &[(FREQ, frequency(1))]);
        reject(list.bytes(), &[(WIDTH, 6)]);
        reject(list.bytes(), &[(MLO_LINKS, 0)]);
        reject(nested(2, link.bytes()).bytes(), &[]);
        reject(
            nested(1, &link.bytes()[..link.bytes().len() - 8]).bytes(),
            &[],
        );
        let mut second = Attributes::default();
        second.put(MLO_LINK_ID, &[1]);
        second.put(MAC, &[4; 6]);
        second.number(FREQ, frequency(1));
        second.number(WIDTH, 1);
        let both = [list.bytes(), nested(2, second.bytes()).bytes()].concat();
        reject(&both, &[(FREQ, frequency(36))]);
        reject(&both[..both.len() - 1], &[]);
        link.number(FREQ, frequency(36));
        reject(nested(1, link.bytes()).bytes(), &[]);
    }

    #[test]
    fn a_station_reconnecting_during_setup_cannot_be_reserved_as_dedicated() {
        let mut station = Attributes::default();
        station.number(IFTYPE, STATION);
        check_station(station.bytes(), None).unwrap();
        station.number(FREQ, frequency(36));
        assert!(check_station(station.bytes(), None).is_err());
        assert!(check_station(station.bytes(), Some(frequency(44))).is_err());
        check_station(station.bytes(), Some(frequency(36))).unwrap();
    }

    #[test]
    fn shared_ap_cannot_start_on_an_incompatible_frequency() {
        for ch in CHANNELS {
            assert_eq!(
                check_channel(Mode::Share, Some(frequency(ch)), &CHANNELS).unwrap(),
                ch
            );
            assert!(
                check_channel(Mode::Dedicated(Some(ch)), Some(frequency(ch)), &CHANNELS).is_err()
            );
        }
        for freq in [None, Some(5260), Some(2417), Some(6135)] {
            assert!(check_channel(Mode::Share, freq, &CHANNELS).is_err());
        }
        assert_eq!(
            check_channel(Mode::Dedicated(Some(36)), None, &CHANNELS).unwrap(),
            36
        );
        assert!(check_channel(Mode::Dedicated(Some(52)), None, &CHANNELS).is_err());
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

    pub(super) fn combination(groups: &[(u32, &[u32])], total: u32, channels: u32) -> Attributes {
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

    pub(super) fn radio(combos: &[&Attributes], software_monitor: bool) -> Attributes {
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
        radio
    }

    pub(super) fn profile(data: &[u8]) -> Radio<'_> {
        Radio {
            data,
            station: &[],
            channels: &[36],
        }
    }

    fn sharing(combos: &[&Attributes], software_monitor: bool) -> Sharing {
        profile(radio(combos, software_monitor).bytes()).support(Mode::Share, AP, 1)
    }

    #[test]
    fn only_shared_sessions_use_a_distinct_concurrent_group_owner_role() {
        let ap_role =
            |mode, data: &[u8]| capabilities::ModeSupport::read(profile(data), mode, false).role;
        let station_ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let go = combination(&[(2, &[STATION, 8]), (1, &[P2P_GO]), (1, &[10])], 3, 2);
        let tx = |missing: Option<u16>| {
            let mut types = Attributes::default();
            let mut replies = Attributes::default();
            for frame in [0x10_u16, 0x30, 0x50, 0x70, 0xa0, 0xd0] {
                if Some(frame) != missing {
                    replies.put(FRAME_TYPE, &frame.to_ne_bytes());
                }
            }
            types.put(P2P_GO as u16, replies.bytes());
            types.put(AP as u16, replies.bytes());
            types
        };
        let mut phy = radio(&[&station_ap, &go], true);
        phy.put(TX_FRAME_TYPES, tx(None).bytes());
        assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
        let mut supported = Attributes::default();
        for role in [STATION, AP, P2P_GO, MONITOR] {
            supported.put(role as u16, &[]);
        }
        phy.put(SUPPORTED, supported.bytes());
        assert_eq!(ap_role(Mode::Share, phy.bytes()), P2P_GO);
        assert_eq!(ap_role(Mode::Dedicated(None), phy.bytes()), AP);
        let receiver = Mode::Receiver {
            ifindex: 4,
            resume: Some(44),
        };
        assert_eq!(ap_role(receiver, phy.bytes()), AP);

        for frame in [0x10, 0x30, 0x50, 0x70, 0xa0] {
            let mut phy = radio(&[&station_ap, &go], true);
            phy.put(SUPPORTED, supported.bytes());
            assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
            phy.put(TX_FRAME_TYPES, tx(Some(frame)).bytes());
            assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
        }

        let mut constrained = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 2);
        constrained.put(3, &[]);
        for (candidate, software) in [
            (go, false),
            (constrained, true),
            (combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 1), true),
            (
                combination(&[(1, &[STATION]), (1, &[P2P_GO, AP])], 2, 2),
                true,
            ),
            (combination(&[(1, &[STATION, P2P_GO])], 2, 2), true),
            (combination(&[(1, &[STATION]), (1, &[8])], 2, 2), true),
        ] {
            let mut phy = radio(&[&station_ap, &candidate], software);
            phy.put(SUPPORTED, supported.bytes());
            phy.put(TX_FRAME_TYPES, tx(None).bytes());
            assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
        }
    }

    fn supports(combos: &[&Attributes], software_monitor: bool) -> bool {
        sharing(combos, software_monitor) != Sharing::Unsupported
    }

    #[test]
    fn sharing_checks_beacon_interval_only_if_every_valid_combination_requires_a_match() {
        let roles = [(1, &[STATION][..]), (1, &[AP][..])];
        let mut constrained = combination(&roles, 2, 1);
        constrained.put(3, &[]);
        let invalid = combination(&roles, 1, 1);
        let support = sharing(&[&constrained, &invalid], true);
        assert_eq!(support, Sharing::MatchBeacon);
        assert!(support.check(&[], || Some(100)).is_ok());
        assert!(support.check(&[], || None).is_ok());
        assert!(support.check(&[], || Some(200)).is_err());

        let unrestricted = combination(&roles, 2, 1);
        let support = sharing(&[&constrained, &unrestricted], true);
        assert!(support.check(&[], || panic!("extra station query")).is_ok());
        assert!(
            Sharing::Unsupported
                .check(&[], || panic!("extra station query"))
                .is_err()
        );
    }

    #[test]
    fn sharing_rejects_narrow_stations_but_allows_a_wider_primary_channel() {
        for width in 0..=13 {
            let mut station = Attributes::default();
            station.number(WIDTH, width);
            let result = Sharing::Supported.check(station.bytes(), || unreachable!());
            if (6..=12).contains(&width) {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NetworkDown);
            } else {
                result.unwrap();
            }
        }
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
