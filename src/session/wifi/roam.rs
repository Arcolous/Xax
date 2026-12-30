// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Scope station settings to a shared session and keep the active connection
//! through a same-network move to a compatible 5 GHz access point.
use super::{
    interface::{RecentAp, XBOX_BEACON_TU, frequency, index, powersave, recent_aps, xbox_channel},
    nm::{marker, nmcli},
    passive::History,
};
use crate::status::ChannelQuality;
use serde::Deserialize;
use std::{
    fs, io,
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const SUPPLICANT: &str = "fi.w1.wpa_supplicant1";
const ROOT: &str = "/fi/w1/wpa_supplicant1";
const IFACE: &str = "fi.w1.wpa_supplicant1.Interface";
const NETWORK: &str = "fi.w1.wpa_supplicant1.Network";

// NetworkManager's multi-AP policy. During play use its single-AP long
// interval, retaining the original weak-signal threshold and short timer.
const NORMAL_SCAN: &str = "simple:30:-65:300";
const PLAY_SCAN: &str = "simple:30:-65:86400";

fn busctl_bytes(args: &[&str]) -> io::Result<Zeroizing<Vec<u8>>> {
    let result = Command::new("/usr/bin/busctl")
        .args(["--system", "--auto-start=no", "--timeout=3"])
        .args(args)
        .process_group(0)
        .output()?;
    let bytes = Zeroizing::new(result.stdout);
    if !result.status.success() {
        let action = match args.first() {
            Some(&"set-property") => "update the temporary network setting",
            Some(&"call") if args.get(4) == Some(&"Roam") => "request the Wi-Fi roam",
            Some(&"call") if args.get(4) == Some(&"AbortScan") => "stop the Wi-Fi list refresh",
            _ => "check the active Wi-Fi connection",
        };
        return Err(io::Error::other(format!(
            "wpa_supplicant could not {action}"
        )));
    }
    Ok(bytes)
}

fn busctl(args: &[&str]) -> io::Result<String> {
    Ok(String::from_utf8_lossy(&busctl_bytes(args)?)
        .trim()
        .to_owned())
}

// The supplicant exposes its in-memory network options as one a{sv}.
// Deserialize only bgscan. Never log the reply or include it in recovery
// state. Its string uses wpa_supplicant.conf quoting on read, not on write.
fn scan_matches(bytes: &[u8], expected: &str) -> io::Result<bool> {
    #[derive(Deserialize)]
    struct Property<T> {
        #[serde(rename = "type")]
        signature: String,
        data: T,
    }
    #[derive(Deserialize)]
    struct Options {
        bgscan: Option<Property<String>>,
    }
    let reply: Property<Options> = serde_json::from_slice(bytes)
        .map_err(|_| io::Error::other("invalid supplicant network options"))?;
    if reply.signature != "a{sv}" {
        return Err(io::Error::other("unexpected supplicant property type"));
    }
    Ok(reply
        .data
        .bgscan
        .is_some_and(|v| v.signature == "s" && v.data == format!("\"{expected}\"")))
}

fn access_points(name: &str, refresh: bool) -> io::Result<String> {
    nmcli(&[
        "-t",
        "-e",
        "no",
        "-f",
        "IN-USE,FREQ,SIGNAL,SSID-HEX,SECURITY,BSSID",
        "device",
        "wifi",
        "list",
        "ifname",
        name,
        "--rescan",
        // Only refresh on a cache miss before a real roam.
        if refresh { "yes" } else { "no" },
    ])
}

#[derive(Clone, Copy)]
struct Ap<'a> {
    active: bool,
    mhz: u32,
    signal: u8,
    ssid: &'a str,
    security: &'a str,
    bssid: &'a str,
}

fn parse(line: &str) -> Option<Ap<'_>> {
    let mut fields = line.splitn(6, ':');
    let active = fields.next()? == "*";
    let mhz = fields.next()?.split_whitespace().next()?.parse().ok()?;
    let signal = fields.next()?.parse().ok()?;
    let ssid = fields.next()?;
    let security = fields.next()?;
    let bssid = fields.next()?;
    if ssid.is_empty()
        || ssid.len() > 64
        || !ssid.len().is_multiple_of(2)
        || !ssid.bytes().all(|b| b.is_ascii_hexdigit())
        || bssid.len() != 17
        || !bssid
            .split(':')
            .all(|b| b.len() == 2 && b.bytes().all(|c| c.is_ascii_hexdigit()))
        || u8::from_str_radix(&bssid[..2], 16).ok()? & 1 != 0
        || bssid == "00:00:00:00:00:00"
    {
        return None;
    }
    Some(Ap {
        active,
        mhz,
        signal,
        ssid,
        security,
        bssid,
    })
}

fn active(rows: &str) -> Option<Ap<'_>> {
    let mut aps = rows.lines().filter_map(parse).filter(|a| a.active);
    let current = aps.next()?;
    aps.next().is_none().then_some(current)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Channel {
    pub channel: u8,
    pub role: u32,
    // Role permitted when the destination uses a different beacon interval.
    pub independent: Option<u32>,
}

pub(super) struct Target {
    original: String,
    original_mhz: u32,
    destination: String,
    pub channel: u8,
    pub role: u32,
}

enum Landing {
    Requested,
    Other(u8),
}

#[derive(Clone, Copy)]
pub(super) enum Search<'a> {
    Probe,
    Startup(Option<&'a History>),
    // NetworkManager has just scanned for its own activation. Never
    // request another scan with a controller on this channel.
    Handoff(u8),
}

// A probe can use cached intervals to rule out incompatible APs. Only
// an actual move requires fresh evidence and can use passive history.
struct Selection<'a> {
    recent: &'a dyn Fn(&str, u32) -> Option<RecentAp>,
    search: Search<'a>,
}

impl Target {
    fn select(
        rows: &str,
        current: u32,
        channels: &[Channel],
        live: Option<Selection<'_>>,
    ) -> io::Result<Self> {
        let from = active(rows)
            .filter(|a| {
                a.mhz == current
                    && matches!(current, 2400..=2500 | 5925..=7125)
                    && !matches!(a.security.trim(), "" | "--")
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "cannot identify a secured active Wi-Fi network",
                )
            })?;
        // Use the binary SSID, including embedded separators and non-UTF8 bytes.
        // Do not select a weaker-only or open AP advertising the same name.
        let eligible = |ap: &Ap<'_>| {
            ap.ssid.eq_ignore_ascii_case(from.ssid)
                && !ap.bssid.eq_ignore_ascii_case(from.bssid)
                && (1..=100).contains(&ap.signal)
                && from
                    .security
                    .split_whitespace()
                    .all(|s| ap.security.split_whitespace().any(|t| t == s))
        };
        let mut mismatched = false;
        let candidates: Vec<_> = rows
            .lines()
            .filter_map(parse)
            .filter(eligible)
            .filter_map(|ap| {
                let choice = channels
                    .iter()
                    .find(|c| c.channel >= 36 && frequency(c.channel) == ap.mhz)?;
                let observed = live.as_ref().and_then(|s| (s.recent)(ap.bssid, ap.mhz));
                // For a preference, use the strongest fresh destination even
                // if NetworkManager still lists a stronger, expired one.
                if current <= 2500
                    && live
                        .as_ref()
                        .is_some_and(|s| !matches!(s.search, Search::Probe))
                    && observed.is_none()
                {
                    return None;
                }
                let role = if observed
                    .and_then(|o| o.interval)
                    .is_some_and(|tu| tu != XBOX_BEACON_TU)
                {
                    let Some(role) = choice.independent else {
                        mismatched = true;
                        return None;
                    };
                    role
                } else {
                    choice.role
                };
                Some((choice.channel, role, ap, observed.is_some()))
            })
            .collect();
        let (mut channel, mut role, mut to, fresh) = candidates.iter().copied()
            .max_by_key(|(_, _, ap, _)| ap.signal)
            .ok_or_else(|| if mismatched {
                io::Error::new(io::ErrorKind::Unsupported,
                    "no 5 GHz access point on this network has a compatible beacon interval. Wi-Fi was left unchanged")
            } else {
                io::Error::other("no compatible 5 GHz access point on this network. Wi-Fi was left unchanged")
            })?;
        if let Some(Selection { search, .. }) = live {
            // Keep the freshness requirement on the strongest viable AP.
            // A stale preferred channel must never trigger a scan.
            if !matches!(search, Search::Probe) && !fresh {
                return Err(io::Error::other(
                    "no recent kernel scan result for the selected 5 GHz access point",
                ));
            }
            // Avoid splitting airtime if a comparably strong AP is already
            // on the live controller channel.
            if let Search::Handoff(xbox) = search
                && let Some((_, same_role, ap, _)) = candidates
                    .iter()
                    .copied()
                    .filter(|(ch, _, ap, fresh)| {
                        *fresh && *ch == xbox && to.signal - ap.signal <= 5
                    })
                    .max_by_key(|(_, _, ap, _)| ap.signal)
            {
                channel = xbox;
                role = same_role;
                to = ap;
            }
            if let Search::Startup(Some(history)) = search
                && from.ssid.eq_ignore_ascii_case(&crate::hex(history.ssid()))
            {
                let rank = |ch| match history.quality(ch) {
                    Some(ChannelQuality::Stable) => 2,
                    None => 1,
                    Some(ChannelQuality::Degraded) => 0,
                };
                // Keep signal strength decisive outside a five-point margin.
                // Only a strictly better rating can change the normal choice.
                if let Some((better, better_role, ap, _)) = candidates
                    .into_iter()
                    .filter(|(ch, _, ap, fresh)| {
                        *fresh && to.signal - ap.signal <= 5 && rank(*ch) > rank(channel)
                    })
                    .max_by_key(|(ch, _, ap, _)| (rank(*ch), ap.signal))
                {
                    println!(
                        "Shared channel history favors channel {better} over {channel} for the 5 GHz connection."
                    );
                    channel = better;
                    role = better_role;
                    to = ap;
                }
            }
        }
        Ok(Self {
            original: from.bssid.into(),
            original_mhz: current,
            destination: to.bssid.into(),
            channel,
            role,
        })
    }

    pub fn find<F: Fn(&str, u32) -> Option<RecentAp>>(
        name: &str,
        current: u32,
        channels: &[Channel],
        search: Search<'_>,
        cache: impl Fn() -> io::Result<F>,
    ) -> io::Result<Self> {
        if channels.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no permitted 5 GHz channel supports sharing. Wi-Fi was left unchanged",
            ));
        }
        let rows = access_points(name, false)?;
        if matches!(search, Search::Probe) {
            // The read-only probe never requires scan privileges or initiates
            // a scan. Use cached intervals only when they affect the role.
            let cache = channels
                .iter()
                .any(|c| c.independent != Some(c.role))
                .then(|| cache().ok())
                .flatten();
            return Self::select(
                &rows,
                current,
                channels,
                cache.as_ref().map(|recent| Selection { recent, search }),
            );
        }
        let choose = |rows: &str, recent: &dyn Fn(&str, u32) -> Option<RecentAp>| {
            Self::select(rows, current, channels, Some(Selection { recent, search }))
        };
        match choose(&rows, &cache()?) {
            Err(e)
                if matches!(search, Search::Startup(_))
                    && e.kind() != io::ErrorKind::Unsupported =>
            {
                let rows = access_points(name, true)?;
                choose(&rows, &cache()?)
            }
            result => result,
        }
    }
}

// Bind all requests to one supplicant process. Its object paths can be
// recycled when the daemon restarts.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Network {
    owner: String,
    interface: String,
    path: String,
}

fn object(reply: &str) -> io::Result<&str> {
    reply
        .strip_prefix("o \"")
        .and_then(|s| s.strip_suffix('"'))
        .filter(|s| s.starts_with('/'))
        .ok_or_else(|| io::Error::other("invalid supplicant object path"))
}

// busctl prints "ao COUNT ..." for an array of object paths. Only a
// complete list of siblings can establish that our object has disappeared.
fn absent(reply: &str, path: &str) -> bool {
    let Some((parent, _)) = path.rsplit_once('/') else {
        return false;
    };
    let mut words = reply.split_ascii_whitespace();
    let (Some("ao"), Some(count)) = (words.next(), words.next()) else {
        return false;
    };
    count == words.clone().count().to_string()
        && words.all(|s| {
            let Some(other) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                return false;
            };
            other != path
                && other.rsplit_once('/').is_some_and(|(base, id)| {
                    base == parent && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
                })
        })
}

fn owner() -> io::Result<String> {
    let reply = busctl(&[
        "call",
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "GetNameOwner",
        "s",
        SUPPLICANT,
    ])?;
    reply
        .strip_prefix("s \"")
        .and_then(|s| s.strip_suffix('"'))
        .filter(|s| s.starts_with(':'))
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("invalid supplicant service owner"))
}

impl Network {
    fn active(name: &str) -> io::Result<Self> {
        let owner = owner()?;
        let reply = busctl(&["call", &owner, ROOT, SUPPLICANT, "GetInterface", "s", name])?;
        let interface = object(&reply)?;
        let reply = busctl(&["get-property", &owner, interface, IFACE, "CurrentNetwork"])?;
        let path = object(&reply)?;
        if !interface.starts_with("/fi/w1/wpa_supplicant1/Interfaces/")
            || !path.starts_with(&format!("{interface}/Networks/"))
        {
            return Err(io::Error::other("missing active supplicant network"));
        }
        Ok(Self {
            owner,
            interface: interface.into(),
            path: path.into(),
        })
    }

    fn matches(&self, releasing: bool) -> io::Result<bool> {
        if owner()? != self.owner {
            return Ok(false);
        }
        let reply = match busctl(&[
            "get-property",
            &self.owner,
            &self.interface,
            IFACE,
            "CurrentNetwork",
        ]) {
            Err(_) if releasing && self.interface_removed() => return Ok(false),
            result => result?,
        };
        let current = object(&reply)?;
        // During a lost association the old network can still exist. Release
        // our restriction so it cannot block the station's own recovery.
        Ok(current == self.path || (releasing && current == "/"))
    }

    // NetworkManager can delete the interface or just its in-memory
    // network during suspend. An access error alone proves neither.
    fn interface_removed(&self) -> bool {
        busctl(&["get-property", &self.owner, ROOT, SUPPLICANT, "Interfaces"])
            .is_ok_and(|list| absent(&list, &self.interface))
    }

    fn network_removed(&self) -> bool {
        match busctl(&[
            "get-property",
            &self.owner,
            &self.interface,
            IFACE,
            "Networks",
        ]) {
            Ok(list) => absent(&list, &self.path),
            Err(_) => self.interface_removed(),
        }
    }

    fn has_scan(&self, policy: &str) -> io::Result<bool> {
        let bytes = busctl_bytes(&[
            "--json=short",
            "get-property",
            &self.owner,
            &self.path,
            NETWORK,
            "Properties",
        ])?;
        scan_matches(&bytes, policy)
    }

    fn set(&self, key: &str, value: &str) -> io::Result<()> {
        // Change exactly one in-memory option on the original network.
        busctl(&[
            "set-property",
            &self.owner,
            &self.path,
            NETWORK,
            "Properties",
            "a{sv}",
            "1",
            key,
            "s",
            value,
        ])?;
        Ok(())
    }
}

// The same saved profile can be reactivated by the user. A new activation
// is a different connection and must never be moved back by our cleanup.
pub(super) fn activation(name: &str) -> io::Result<Option<String>> {
    let path = nmcli(&["-g", "GENERAL.CON-PATH", "device", "show", name])?;
    if matches!(path.as_str(), "" | "--" | "/") {
        return Ok(None);
    }
    if !path.starts_with("/org/freedesktop/NetworkManager/ActiveConnection/") {
        return Err(io::Error::other(
            "missing active NetworkManager Wi-Fi connection",
        ));
    }
    Ok(Some(path))
}

// A profile can require a particular radio even when it has no BSSID
// lock. nmcli trims the two empty fields preceding an unset channel.
fn unrestricted(activation: &str) -> io::Result<bool> {
    Ok(nmcli(&[
        "-g",
        "802-11-wireless.bssid,802-11-wireless.band,802-11-wireless.channel",
        "connection",
        "show",
        "apath",
        activation,
    ])? == "0")
}

fn station_aps(name: &str, parent: u32) -> io::Result<String> {
    if index(&Path::new("/sys/class/net").join(name))? != parent {
        return Err(io::Error::other("Wi-Fi station identity changed"));
    }
    access_points(name, false)
}

// Only record the settings that need releasing. A crashed service must
// remove its temporary restriction without initiating another roam.
#[derive(serde::Serialize, serde::Deserialize)]
struct Changes {
    parent: u32,
    phy: u32,
    activation: String,
    // Only a 6 GHz roam owns a BSSID restriction. Direct sharing can
    // independently own the background scan interval during play.
    network: Option<Network>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bgscan: Option<Network>,
    power_save: bool,
}

impl Changes {
    fn record(&self, name: &str) -> io::Result<()> {
        if let Some(file) = marker(name, "shared") {
            let temp = file.with_extension("tmp");
            fs::write(&temp, serde_json::to_vec(self)?)?;
            fs::rename(temp, file)?;
        }
        Ok(())
    }

    fn same_card(&self, name: &str) -> io::Result<bool> {
        let path = Path::new("/sys/class/net").join(name);
        Ok(path.join("phy80211").try_exists()?
            && index(&path)? == self.parent
            && fs::read_to_string(path.join("phy80211/index"))?
                .trim()
                .parse::<u32>()
                == Ok(self.phy))
    }

    fn same_station(&self, name: &str) -> io::Result<bool> {
        Ok(self.same_card(name)? && activation(name)?.as_ref() == Some(&self.activation))
    }

    // A disconnected station or a stopped NetworkManager cannot authorize a
    // return roam. The original supplicant object and power setting can
    // still be released independently on the same card.
    fn release(&self, name: &str) -> io::Result<bool> {
        match self.release_once(name) {
            Ok(unchanged) => Ok(unchanged),
            Err(e) => {
                // NM and the supplicant can briefly lose the station as
                // firmware recovers. Recheck ownership on the retry. Never
                // force a return roam across a gap in that evidence.
                eprintln!("Retrying shared Wi-Fi cleanup after an error: {e}");
                thread::sleep(Duration::from_millis(250));
                self.release_once(name).map(|_| false)
            }
        }
    }

    fn release_once(&self, name: &str) -> io::Result<bool> {
        if !self.same_card(name)? {
            return Ok(false);
        }
        let same_activation = match activation(name) {
            Ok(Some(active)) if active != self.activation => return Ok(false),
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(e) if e.kind() == io::ErrorKind::NotConnected => false,
            Err(e) => return Err(e),
        };
        // A failure restoring one setting must not strand the others.
        let scans = self.restore_scans();
        let pin = self.unpin();
        if self.power_save {
            powersave::set(self.parent, self.phy, true)?;
            println!("Restored Wi-Fi power saving.");
        }
        let scans = scans?;
        let pin = pin?;
        Ok(same_activation && scans && pin)
    }

    fn restore_scans(&self) -> io::Result<bool> {
        let Some(network) = &self.bgscan else {
            return Ok(true);
        };
        if !network.matches(true)? {
            return Ok(false);
        }
        // Another client may have changed this same network in place.
        let restore = || {
            if !network.has_scan(PLAY_SCAN)? {
                return Ok(false);
            }
            network.set("bgscan", NORMAL_SCAN)?;
            println!("Restored Wi-Fi background scan timing.");
            Ok(true)
        };
        match restore() {
            Err(_) if network.network_removed() => Ok(false),
            result => result,
        }
    }

    fn unpin(&self) -> io::Result<bool> {
        if let Some(network) = &self.network {
            if !network.matches(true)? {
                return Ok(false);
            }
            match network.set("bssid", "any") {
                Err(_) if network.network_removed() => return Ok(false),
                result => result?,
            }
            println!("Released temporary 5 GHz restriction.");
        }
        Ok(true)
    }
}

// Closing the owning nl80211 socket schedules asynchronous removal. A
// recovering driver can take several seconds to finish stopping its AP.
// Keep the station pinned until both interfaces are gone, even on a stall.
pub(super) fn wait_for_removal(phy: u32) -> io::Result<()> {
    let net = Path::new("/sys/class/net");
    let ap = net.join(format!("xax{phy}ap"));
    let monitor = net.join(format!("xax{phy}rx"));
    let deadline = Instant::now() + Duration::from_secs(7);
    while ap.try_exists()? || monitor.try_exists()? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "temporary Wi-Fi interfaces are still present",
            ));
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

pub(super) fn restore_service(name: &str) -> io::Result<()> {
    let Some(file) = marker(name, "shared") else {
        return Ok(());
    };
    let bytes = match fs::read(&file) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let changes: Changes = serde_json::from_slice(&bytes)?;
    let removed = wait_for_removal(changes.phy);
    changes.release(name)?;
    fs::remove_file(file)?;
    removed
}

// A replan can follow a rejected roam, a move to a different AP, or
// the last controller leaving a split-channel session. Respect the AP
// NetworkManager chose for the rest of that activation.
#[derive(Clone, Default)]
pub(super) struct Preference(Arc<Mutex<Option<String>>>);

impl Preference {
    fn first(&self, activation: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .replace(activation.to_owned())
            .as_deref()
            != Some(activation)
    }
}

pub(super) struct SharedConnection {
    name: String,
    changes: Changes,
    target: Option<Target>,
    first: bool,
    armed: bool,
    restore_on_exit: bool,
}

impl SharedConnection {
    pub fn same_station(&self) -> io::Result<bool> {
        self.changes.same_station(&self.name)
    }

    pub fn start(
        name: &str,
        parent: u32,
        phy: u32,
        target: Option<Target>,
        preference: &Preference,
    ) -> io::Result<Option<Self>> {
        // Only cold startup can wait for temporary interfaces to disappear.
        if let Some(path) = marker(name, "shared")
            && path.try_exists()?
        {
            return Err(io::Error::other(
                "previous Wi-Fi settings still need restoration",
            ));
        }
        // Direct sharing also works without NetworkManager. Only change
        // station settings when we can identify the active connection.
        let activation_path = match activation(name) {
            Ok(Some(value)) => value,
            _ if target.is_none() => return Ok(None),
            Ok(None) => {
                return Err(io::Error::other(
                    "missing active NetworkManager Wi-Fi connection",
                ));
            }
            Err(e) => return Err(e),
        };
        let network = if let Some(to) = &target {
            if !unrestricted(&activation_path)? {
                return Err(io::Error::other(
                    "the active Wi-Fi profile restricts the access point, band or channel",
                ));
            }
            let network = Network::active(name)?;
            if active(&station_aps(name, parent)?).is_none_or(|ap| {
                ap.mhz != to.original_mhz || !ap.bssid.eq_ignore_ascii_case(&to.original)
            }) || activation(name)?.as_ref() != Some(&activation_path)
            {
                return Err(io::Error::other("Wi-Fi changed before sharing could start"));
            }
            Some(network)
        } else {
            None
        };
        let mut guard = SharedConnection {
            name: name.to_owned(),
            first: preference.first(&activation_path),
            changes: Changes {
                parent,
                phy,
                activation: activation_path,
                network,
                bgscan: None,
                power_save: false,
            },
            target,
            armed: false,
            restore_on_exit: true,
        };
        if let (Some(to), Some(network)) = (&guard.target, &guard.changes.network) {
            println!(
                "Sharing Wi-Fi on 5 GHz using the existing network connection (channel {}).",
                to.channel
            );
            // A 2.4 GHz channel outside the Xbox channel list also needs
            // a move, but only a 6 GHz origin owns a pin and return roam.
            let temporary = to.original_mhz >= 5925;
            let result = guard.move_to(network, &to.destination, Some(&to.original));
            if !temporary {
                guard.target = None;
                guard.changes.network = None;
            }
            if let Landing::Other(_) = result? {
                // No overrides were applied. Leave the AP chosen by
                // NetworkManager alone, including during Drop.
                guard.target = None;
                return Err(super::station_changed());
            }
        }
        // Drivers without station power-saving control need no override.
        guard.changes.power_save = match powersave::enabled(parent, phy) {
            Ok(value) => value,
            Err(e) if e.kind() == io::ErrorKind::Unsupported => false,
            Err(e) => {
                eprintln!("Cannot check Wi-Fi power saving: {e}");
                false
            }
        };
        if !guard.changes.same_station(name)? {
            return Err(io::Error::other("Wi-Fi changed before sharing could start"));
        }
        if let (Some(to), Some(network)) = (&guard.target, &guard.changes.network)
            && (!network.matches(false)?
                || active(&station_aps(name, parent)?).is_none_or(|ap| ap.bssid != to.destination))
        {
            return Err(io::Error::other("Wi-Fi changed after roaming"));
        }
        guard.changes.record(name)?;
        guard.armed = true;
        if let (Some(to), Some(network)) = (&guard.target, &guard.changes.network) {
            network.set("bssid", &to.destination)?;
            println!("Holding the selected 5 GHz access point for this session.");
        }
        if guard.changes.power_save {
            powersave::set(parent, phy, false)?;
            println!("Paused Wi-Fi power saving for this session.");
        }
        Ok(Some(guard))
    }

    // A working 2.4 GHz connection is a valid fallback. Make one request
    // on this activation, without a BSSID lock or a forced return to 2.4 GHz.
    // The caller rechecks the actual kernel channel before using it.
    pub fn prefer_five<F: Fn(&str, u32) -> Option<RecentAp>>(
        &self,
        current: u32,
        channels: &[Channel],
        search: Search<'_>,
        cache: impl Fn() -> io::Result<F>,
    ) -> Option<(u8, u32)> {
        if !self.first
            || !(2400..=2500).contains(&current)
            || channels.is_empty()
            || self.target.is_some()
            || matches!(search, Search::Probe)
            || !unrestricted(&self.changes.activation).unwrap_or(false)
        {
            return None;
        }
        let network = Network::active(&self.name).ok()?;
        let parent = self.changes.parent;
        let to = Target::find(&self.name, current, channels, search, &cache).ok()?;
        // A refresh, an interactive network selection or a device replacement
        // can invalidate the original evidence while finding a candidate.
        let rows = station_aps(&self.name, parent).ok()?;
        let from = active(&rows)?;
        if from.mhz != current
            || !from.bssid.eq_ignore_ascii_case(&to.original)
            || !self.changes.same_station(&self.name).ok()?
            || !network.matches(false).ok()?
            || cache().ok()?(&to.destination, frequency(to.channel)).is_none()
            || Path::new(crate::power::SLEEP).try_exists().ok()?
        {
            return None;
        }
        println!(
            "Preferring 5 GHz on this Wi-Fi network (channel {}).",
            to.channel
        );
        match self.move_to(&network, &to.destination, Some(&to.original)) {
            Ok(Landing::Requested) => Some((to.channel, to.role)),
            // During a handoff the AP role is fixed. The caller verifies
            // the actual station channel and concurrency again before resume.
            Ok(Landing::Other(channel)) if matches!(search, Search::Handoff(_)) => {
                Some((channel, to.role))
            }
            Ok(Landing::Other(_)) => None,
            Err(e) => {
                eprintln!(
                    "Optional 5 GHz move did not complete ({e}). Checking the current channel."
                );
                None
            }
        }
    }

    // Runs on the watcher thread during pairing, setup and play.
    // A pending crash marker isn't proof that the D-Bus call succeeded.
    pub fn set_playing(&mut self, playing: bool) -> io::Result<()> {
        if (!playing && self.changes.bgscan.is_none()) || !self.changes.same_station(&self.name)? {
            return Ok(());
        }
        if !playing {
            self.changes.restore_scans()?;
            let original = self.changes.bgscan.take();
            if let Err(e) = self.changes.record(&self.name) {
                self.changes.bgscan = original;
                return Err(e);
            }
            return Ok(());
        }

        // Retry only on the original network, and only if its setting
        // is still the normal one. A timed-out write may have landed.
        let network = match self
            .changes
            .bgscan
            .as_ref()
            .or(self.changes.network.as_ref())
        {
            Some(pinned) => pinned.clone(),
            None => Network::active(&self.name)?,
        };
        if !network.has_scan(NORMAL_SCAN)?
            || !network.matches(false)?
            || !self.changes.same_station(&self.name)?
        {
            return Ok(());
        }
        // Arm crash recovery before the write. Even a timed-out D-Bus
        // request can have reached the supplicant.
        if self.changes.bgscan.is_none() {
            self.changes.bgscan = Some(network);
            if let Err(e) = self.changes.record(&self.name) {
                self.changes.bgscan = None;
                return Err(e);
            }
        }
        let network = self.changes.bgscan.as_ref().unwrap();
        network.set("bgscan", PLAY_SCAN)?;
        if !network.has_scan(PLAY_SCAN)? {
            return Err(io::Error::other(
                "Wi-Fi background scan interval was not applied",
            ));
        }
        println!(
            "Deferred periodic Wi-Fi scans during controller setup and play. Weak-signal roaming remains enabled."
        );
        Ok(())
    }

    // Only the supplicant that owns this activation can interrupt its
    // current scan. Never issue a radio-wide abort on a connected card.
    pub fn stop_refresh(&self, still_playing: impl FnOnce() -> bool) -> io::Result<bool> {
        if !self.changes.same_station(&self.name)? {
            return Ok(false);
        }
        let current;
        let network = match self
            .changes
            .bgscan
            .as_ref()
            .or(self.changes.network.as_ref())
        {
            Some(network) => network,
            None => {
                current = Network::active(&self.name)?;
                &current
            }
        };
        // Multi-AP networks use the deferred policy. A single-AP
        // NetworkManager connection can already have this interval.
        if !network.matches(false)?
            || !network.has_scan(PLAY_SCAN)?
            || busctl(&[
                "get-property",
                &network.owner,
                &network.interface,
                IFACE,
                "State",
            ])? != r#"s "completed""#
            || busctl(&[
                "get-property",
                &network.owner,
                &network.interface,
                IFACE,
                "Scanning",
            ])? != "b true"
            || !still_playing()
        {
            return Ok(false);
        }
        busctl(&[
            "call",
            &network.owner,
            &network.interface,
            IFACE,
            "AbortScan",
        ])?;
        Ok(true)
    }

    fn move_to(&self, network: &Network, bssid: &str, source: Option<&str>) -> io::Result<Landing> {
        busctl(&[
            "call",
            &network.owner,
            &network.interface,
            IFACE,
            "Roam",
            "s",
            bssid,
        ])?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            let rows = station_aps(&self.name, self.changes.parent)?;
            let Some(ap) = active(&rows) else { continue };
            // A return roam must reach the exact original BSSID.
            let requested = ap.bssid.eq_ignore_ascii_case(bssid);
            let alternate = source
                .filter(|original| !requested && !ap.bssid.eq_ignore_ascii_case(original))
                .and_then(|_| xbox_channel(ap.mhz));
            if (requested || alternate.is_some())
                && busctl(&[
                    "get-property",
                    &network.owner,
                    &network.interface,
                    IFACE,
                    "State",
                ])? == r#"s "completed""#
            {
                if !self.changes.same_station(&self.name)? || !network.matches(false)? {
                    return Err(io::Error::other("Wi-Fi connection changed during roam"));
                }
                if let Some(channel) = alternate {
                    println!(
                        "Wi-Fi settled on {} MHz. Checking that connection for sharing.",
                        ap.mhz
                    );
                    return Ok(Landing::Other(channel));
                }
                return Ok(Landing::Requested);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Wi-Fi did not complete the requested roam",
        ))
    }

    pub fn suppress_return(&mut self) {
        self.restore_on_exit = false;
    }

    pub fn session_ended(&mut self, result: &io::Result<()>, suppress_return: bool) {
        self.restore_on_exit = !suppress_return
            && !result
                .as_ref()
                .is_err_and(|e| super::reception_stalled(e) || super::is_station_change(e));
    }

    fn release_settings(&mut self) -> io::Result<bool> {
        let unchanged = self.changes.release(&self.name)?;
        if let Some(path) = marker(&self.name, "shared") {
            fs::remove_file(path)?;
        }
        self.armed = false;
        Ok(unchanged)
    }

    // The station is gone but the controller AP still belongs to this
    // session. Undo only our temporary settings, without a return roam.
    pub fn disconnected(&mut self) -> io::Result<()> {
        self.target = None;
        self.release_settings().map(drop)
    }

    // A wake session keeps the AP, so it cannot wait for its removal.
    // Only direct sharing is eligible. Restore station power saving now
    // and leave any subsequent connection entirely to the network manager.
    pub fn prepare_wake(&mut self) -> io::Result<()> {
        if self.target.is_some() || self.changes.network.is_some() {
            return Err(io::Error::other(
                "cannot keep a temporary roam during suspend",
            ));
        }
        if self.armed && !self.release_settings()? {
            return Err(io::Error::other("Wi-Fi connection changed before suspend"));
        }
        Ok(())
    }

    // Explicit radio checks must report a failed cleanup before printing
    // success. Consume each action once so Drop cannot repeat a failed roam.
    pub fn restore(&mut self) -> io::Result<()> {
        let target = self.target.take();
        if !self.armed && target.is_none() {
            return Ok(());
        }
        // Always undo our overrides, even if removal timed out. Never
        // request another roam while an interface might still be active.
        let removed = wait_for_removal(self.changes.phy);
        if std::mem::take(&mut self.armed) && !self.release_settings()? {
            self.restore_on_exit = false;
        }
        removed?;
        let (Some(target), Some(network)) = (target, &self.changes.network) else {
            return Ok(());
        };
        if !self.restore_on_exit || Path::new(crate::power::SLEEP).is_dir() {
            return Ok(());
        }
        let unchanged = || -> io::Result<bool> {
            Ok(!Path::new(crate::power::SLEEP).try_exists()?
                && self.changes.same_station(&self.name)?
                && network.matches(false)?
                && active(&station_aps(&self.name, self.changes.parent)?)
                    .is_some_and(|ap| ap.bssid == target.destination))
        };
        if !unchanged()? {
            return Ok(());
        }
        let recent = || {
            recent_aps(self.changes.parent)
                .map(|seen| seen(&target.original, target.original_mhz).is_some())
        };
        if !recent()? {
            // A forced roam to an expired BSS can disconnect an otherwise
            // healthy station. All Xbox interfaces and overrides are gone
            // before refreshing, and a scan can itself change the station.
            access_points(&self.name, true)?;
            if !unchanged()? {
                return Ok(());
            }
            if !recent()? {
                eprintln!(
                    "Original 6 GHz access point absent from the recent kernel scan. Leaving roaming to NetworkManager."
                );
                return Ok(());
            }
        }
        self.move_to(network, &target.original, None)?;
        println!("Returned to the original 6 GHz access point.");
        Ok(())
    }
}

impl Drop for SharedConnection {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("Cannot restore the original Wi-Fi settings: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_policy_requires_the_exact_quoted_network_option() -> io::Result<()> {
        let reply = |value: &str| {
            serde_json::to_vec(&serde_json::json!({
                "type": "a{sv}",
                "data": {
                    "ssid": {"type":"s","data": "\"simple:30:-65:300\""},
                    "bgscan": {"type":"s","data": value}
                }
            }))
            .unwrap()
        };
        let original = reply(r#""simple:30:-65:300""#);
        assert!(scan_matches(&original, NORMAL_SCAN)?);
        assert!(!scan_matches(&original, PLAY_SCAN)?);
        assert!(scan_matches(&reply(r#""simple:30:-65:86400""#), PLAY_SCAN)?);
        for policy in [
            "",
            r#""""#,
            NORMAL_SCAN,
            r#""simple:30:-70:86400""#,
            r#""simple:30:-65:300:1""#,
            r#""learn:30:-65:300""#,
        ] {
            assert!(!scan_matches(&reply(policy), NORMAL_SCAN)?);
        }
        assert!(!scan_matches(
            br#"{"type":"a{sv}","data":{}}"#,
            NORMAL_SCAN
        )?);
        for invalid in [r#"{"type":"s","data":{}}"#, "private metadata"] {
            let err = scan_matches(invalid.as_bytes(), NORMAL_SCAN).unwrap_err();
            assert!(!err.to_string().contains(invalid));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires the isolated station and service directory in tests/wifi-toggle.sh"]
    fn shared_scan_lifecycle() -> io::Result<()> {
        let name = "wl-card";
        let file = marker(name, "shared").expect("missing simulated service directory");
        assert!(!Path::new("/sys/class/net/wl-card").is_symlink());
        let preference = Preference::default();
        let mut shared = SharedConnection::start(name, 23, 5, None, &preference)?.unwrap();
        assert!(shared.first);
        let network = Network::active(name)?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        fs::write("/tmp/reject-scan", "")?;
        assert!(shared.set_playing(true).is_err());
        assert!(network.has_scan(NORMAL_SCAN)?);
        fs::remove_file("/tmp/reject-scan")?;
        shared.set_playing(true)?;
        assert!(network.has_scan(PLAY_SCAN)?);
        let state: Changes = serde_json::from_slice(&fs::read(&file)?)?;
        assert!(state.bgscan.is_some() && state.network.is_none());
        // Only a live refresh on this activation, with play still active,
        // may be cancelled. A missing AbortScan must leave bgscan usable.
        assert!(!shared.stop_refresh(|| true)?);
        fs::write("/tmp/list-refresh", "")?;
        fs::write("/tmp/associating", "")?;
        assert!(!shared.stop_refresh(|| true)?);
        assert!(!shared.stop_refresh(|| false)?);
        fs::write("/tmp/no-abort", "")?;
        assert!(shared.stop_refresh(|| true).is_err());
        fs::remove_file("/tmp/no-abort")?;
        assert!(network.has_scan(PLAY_SCAN)?);
        assert!(shared.stop_refresh(|| true)?);
        assert!(!shared.stop_refresh(|| true)?);
        fs::write("/tmp/list-refresh", "")?;
        // Recheck only the known default on the original connection. The
        // simulated supplicant rejects redundant writes of the play value.
        shared.set_playing(true)?;
        fs::write("/tmp/bgscan", "simple:10:-80:90")?;
        shared.set_playing(true)?;
        assert!(network.has_scan("simple:10:-80:90")?);
        assert!(!shared.stop_refresh(|| true)?);
        fs::write("/tmp/bgscan", PLAY_SCAN)?;
        fs::write(
            "/tmp/activation",
            "/org/freedesktop/NetworkManager/ActiveConnection/12",
        )?;
        assert!(!shared.stop_refresh(|| true)?);
        fs::write("/tmp/bgscan", NORMAL_SCAN)?;
        shared.set_playing(true)?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        fs::write("/tmp/activation", &state.activation)?;
        shared.set_playing(true)?;
        assert!(network.has_scan(PLAY_SCAN)?);
        fs::write("/tmp/reject-scan", "")?;
        assert!(shared.set_playing(false).is_err());
        assert!(network.has_scan(PLAY_SCAN)?);
        fs::remove_file("/tmp/reject-scan")?;
        shared.set_playing(false)?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        assert!(!shared.stop_refresh(|| true)?);
        assert_eq!(fs::read_to_string("/tmp/play-aborts")?, "abort\n");
        fs::remove_file("/tmp/list-refresh")?;
        fs::remove_file("/tmp/completions")?;
        shared.set_playing(true)?;
        shared.prepare_wake()?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        assert!(!file.try_exists()?);
        // Losing carrier must restore the scan interval even though the
        // controller AP and monitor remain live and no activation exists.
        let mut shared = SharedConnection::start(name, 23, 5, None, &preference)?.unwrap();
        assert!(!shared.first);
        shared.set_playing(true)?;
        fs::write("/tmp/activation", "")?;
        for path in ["/sys/class/net/xax5ap", "/sys/class/net/xax5rx"] {
            fs::create_dir(path)?;
        }
        shared.disconnected()?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        assert!(!file.try_exists()?);
        assert!(!shared.armed);
        drop(shared);
        // A matching reconnect must acquire the new activation's settings
        // without waiting for the controller interfaces or pinning a BSSID.
        let activation = "/org/freedesktop/NetworkManager/ActiveConnection/9";
        fs::write("/tmp/activation", activation)?;
        let mut shared = SharedConnection::start(name, 23, 5, None, &preference)?.unwrap();
        assert!(shared.first);
        shared.set_playing(true)?;
        let changes: Changes = serde_json::from_slice(&fs::read(&file)?)?;
        assert_eq!(changes.activation, activation);
        assert!(changes.network.is_none());
        assert!(network.has_scan(PLAY_SCAN)?);
        shared.disconnected()?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        assert!(!file.try_exists()?);
        fs::write("/tmp/activation", "")?;
        for path in ["/sys/class/net/xax5ap", "/sys/class/net/xax5rx"] {
            fs::remove_dir(path)?;
        }
        Ok(())
    }

    fn choices(channels: &[u8]) -> Vec<Channel> {
        channels
            .iter()
            .map(|&channel| Channel {
                channel,
                role: 3,
                independent: Some(3),
            })
            .collect()
    }

    // The SSID bytes include both ':' and non-UTF-8 data.
    const SOURCE: &str = "*:6135 MHz:97:413AFF:WPA3:02:00:00:00:00:01";
    const GOOD: &str = ":5220 MHz:65:413AFF:WPA2 WPA3:02:00:00:00:00:02";
    const LOW: &str = "*:2437 MHz:97:413AFF:WPA3:02:00:00:00:00:01";

    #[test]
    fn prefer_a_fresh_compatible_five_ghz_ap_and_avoid_splitting_similar_signals() {
        let neighbor = ":5180 MHz:60:413aff:WPA3:02:00:00:00:00:03";
        let rows = format!("{LOW}\n{GOOD}\n{neighbor}");
        let select = |rows: &str, search, stale| {
            Target::select(
                rows,
                2437,
                &choices(&[1, 6, 36, 44]),
                Some(Selection {
                    recent: &|_, mhz| (mhz != stale).then(RecentAp::default),
                    search,
                }),
            )
            .ok()
            .map(|t| t.channel)
        };
        let startup = Search::Startup(None);
        let handoff = Search::Handoff(36);
        assert_eq!(select(&rows, startup, 0), Some(44));
        assert_eq!(select(&rows, startup, 5220), Some(36));
        assert_eq!(select(&rows, handoff, 0), Some(36));
        assert_eq!(select(&rows, handoff, 5180), Some(44));
        assert_eq!(select(&rows.replace(":60:", ":59:"), handoff, 0), Some(44));
        assert_eq!(select(&format!("{LOW}\n{GOOD}"), handoff, 5220), None);
        for other in [
            GOOD.replace("413AFF", "413AFE"),
            GOOD.replace("WPA2 WPA3", "WPA2"),
            GOOD.replace("WPA2 WPA3", "--"),
            GOOD.replace("5220", "5240"),
            GOOD.replace("5220", "2412"),
            GOOD.replace("5220", "6135"),
        ] {
            assert_eq!(select(&format!("{LOW}\n{other}"), startup, 0), None);
        }
    }

    #[test]
    #[ignore = "requires the isolated station and simulated supplicant in tests/wifi-toggle.sh"]
    fn optional_five_ghz_roam_preserves_the_activation_and_profile() -> io::Result<()> {
        let name = "wl-card";
        let file = marker(name, "shared").unwrap();
        assert!(!Path::new("/sys/class/net/wl-card").is_symlink());
        let guard = SharedConnection::start(name, 23, 5, None, &Preference::default())?.unwrap();
        let channels = choices(&[44]);
        let handoff = Search::Handoff(36);
        let cache = || Ok(|_: &str, mhz| (mhz == 5220).then(RecentAp::default));
        let prefer = |search| guard.prefer_five(2437, &channels, search, cache);
        fs::write("/tmp/roam-aps", LOW)?;
        assert!(prefer(handoff).is_none());
        fs::write("/tmp/roam-aps", format!("{LOW}\n{GOOD}"))?;
        for lock in ["02:00:00:00:00:01\n\n0", "\nbg\n0", "\n\n6"] {
            fs::write("/tmp/locked", lock)?;
            assert!(prefer(handoff).is_none());
        }
        fs::remove_file("/tmp/locked")?;
        assert!(prefer(Search::Probe).is_none());
        assert!(
            guard
                .prefer_five(2437, &channels, handoff, || Ok(|_: &str, _| None))
                .is_none()
        );
        assert!(!Path::new("/tmp/roams").exists());
        assert_eq!(prefer(handoff), Some((44, 3)));
        assert!(guard.changes.same_station(name)?);
        assert_eq!(active(&station_aps(name, 23)?).unwrap().mhz, 5220);
        let changes: Changes = serde_json::from_slice(&fs::read(&file)?)?;
        assert!(changes.network.is_none());
        drop(guard);
        assert!(!file.try_exists()?);
        assert_eq!(fs::read_to_string("/tmp/roams")?, "requested\n");
        assert!(!Path::new("/tmp/scans").exists());

        // NetworkManager may complete on a different permitted AP. Report
        // its real channel to the watcher instead of tearing down the GO.
        fs::write("/tmp/roam-aps", format!("{LOW}\n{GOOD}"))?;
        fs::write("/tmp/other-ap", "")?;
        let guard = SharedConnection::start(name, 23, 5, None, &Preference::default())?.unwrap();
        assert_eq!(
            guard.prefer_five(2437, &channels, handoff, cache),
            Some((161, 3))
        );
        drop(guard);
        fs::remove_file("/tmp/other-ap")?;
        assert!(!Path::new("/tmp/scans").exists());

        // Only a cold start can refresh a missing candidate, once.
        fs::write("/tmp/roam-aps", LOW)?;
        fs::write("/tmp/refreshed", format!("{LOW}\n{GOOD}"))?;
        let guard = SharedConnection::start(name, 23, 5, None, &Preference::default())?.unwrap();
        assert_eq!(
            guard.prefer_five(2437, &channels, Search::Startup(None), cache),
            Some((44, 3))
        );
        drop(guard);
        assert_eq!(fs::read_to_string("/tmp/scans")?, "requested\n");

        // Channel 3 can't host an Xbox session. Even with no co-channel
        // fallback, a move from 2.4 GHz must not pin or force a return.
        let rows = format!("{}\n{GOOD}", LOW.replace("2437", "2422"));
        fs::write("/tmp/roam-aps", &rows)?;
        let target = Target::find(name, 2422, &channels, Search::Startup(None), cache)?;
        let guard =
            SharedConnection::start(name, 23, 5, Some(target), &Preference::default())?.unwrap();
        assert!(guard.target.is_none() && guard.changes.network.is_none());
        drop(guard);
        assert_eq!(active(&station_aps(name, 23)?).unwrap().mhz, 5220);
        assert_eq!(fs::read_to_string("/tmp/roams")?, "requested\n".repeat(4));
        assert!(!Path::new("/tmp/nm-changes").exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires the isolated station and simulated supplicant in tests/wifi-toggle.sh"]
    fn shared_roam_lands_on_another_channel() -> io::Result<()> {
        let name = "wl-card";
        assert!(marker(name, "shared").is_some());
        assert!(!Path::new("/sys/class/net/wl-card").is_symlink());
        let rows = format!("{SOURCE}\n{GOOD}");
        let target = Target::select(&rows, 6135, &choices(&[6, 44]), None)?;
        fs::write("/tmp/roam-aps", rows)?;
        fs::write("/tmp/associating", "")?;
        let start = Instant::now();
        let preference = Preference::default();
        let result = SharedConnection::start(name, 23, 5, Some(target), &preference);
        assert!(result.as_ref().is_err_and(super::super::is_station_change));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(
            xbox_channel(active(&station_aps(name, 23)?).unwrap().mhz),
            Some(6)
        );
        // A replan on the same activation accepts NetworkManager's choice.
        let fallback = SharedConnection::start(name, 23, 5, None, &preference)?.unwrap();
        assert!(
            fallback
                .prefer_five(2437, &choices(&[44]), Search::Startup(None), || recent_aps(
                    23
                ))
                .is_none()
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires XAX_TEST_WIFI with a recently seen NetworkManager access point"]
    fn linux_wifi_cached_scan() -> io::Result<()> {
        let name = std::env::var("XAX_TEST_WIFI").unwrap_or_default();
        if !super::super::interface::valid_name(&name) {
            return Err(io::Error::other("set XAX_TEST_WIFI to the station name"));
        }
        // Read only. No scan request or BSSID/SSID output.
        let parent = index(&Path::new("/sys/class/net").join(&name))?;
        let rows = access_points(&name, false)?;
        let ap = active(&rows).ok_or_else(|| io::Error::other("no active access point"))?;
        let recent = recent_aps(parent)?;
        assert!(recent(ap.bssid, ap.mhz).is_some());
        assert!(recent(ap.bssid, 0).is_none());
        Ok(())
    }

    #[test]
    fn require_a_complete_list_of_sibling_paths_to_confirm_removal() {
        let removed = |reply| absent(reply, "/Interfaces/3/Networks/1");
        assert!(removed("ao 0"));
        assert!(removed(
            r#"ao 2 "/Interfaces/3/Networks/10" "/Interfaces/3/Networks/0""#
        ));
        for reply in [
            "ao +0",
            r#"ao 0 "/Interfaces/3/Networks/2""#,
            r#"ao 1 "/Interfaces/4/Networks/2""#,
            r#"ao 1 "/Interfaces/3/Networks/""#,
            r#"ao 2 "/Interfaces/3/Networks/0" "/Interfaces/3/Networks/1""#,
        ] {
            assert!(!removed(reply), "{reply}");
        }
    }

    #[test]
    fn a_receive_stall_skips_roaming_and_prevents_service_restart() {
        let mut guard = SharedConnection {
            name: "test".into(),
            first: true,
            changes: Changes {
                parent: 3,
                phy: 0,
                activation: String::new(),
                network: None,
                bgscan: None,
                power_save: false,
            },
            restore_on_exit: false,
            armed: false,
            target: None,
        };
        guard.session_ended(&Ok(()), true);
        assert!(!guard.restore_on_exit);
        guard.session_ended(&Ok(()), false);
        assert!(guard.restore_on_exit);
        guard.session_ended(&Err(io::Error::other("ordinary failure")), false);
        assert!(guard.restore_on_exit);
        let stall = Err(io::Error::other(super::super::ReceptionStalled));
        guard.session_ended(&stall, false);
        assert!(!guard.restore_on_exit);
        assert_eq!(crate::exit_status(stall), std::process::ExitCode::from(69));
    }

    #[test]
    fn no_permitted_destination_never_queries_or_refreshes_wifi() {
        for search in [Search::Probe, Search::Startup(None), Search::Handoff(36)] {
            assert!(
                Target::find("", 6135, &[], search, || recent_aps(0))
                    .is_err_and(|e| e.kind() == io::ErrorKind::Unsupported)
            );
        }
    }

    #[test]
    fn known_incompatible_beacons_cannot_displace_a_viable_roam_target() {
        let rows = format!("{SOURCE}\n{GOOD}\n:5180 MHz:60:413AFF:WPA3:02:00:00:00:00:03");
        let select = |channels: &[Channel], interval, live| {
            Target::select(
                &rows,
                6135,
                channels,
                Some(Selection {
                    recent: &|_, freq| {
                        Some(RecentAp {
                            interval: if freq == 5220 { interval } else { Some(100) },
                        })
                    },
                    search: if live {
                        Search::Startup(None)
                    } else {
                        Search::Probe
                    },
                }),
            )
        };
        for live in [true, false] {
            let mut channels = choices(&[44, 36]);
            channels[0].independent = None;
            assert_eq!(select(&channels, Some(102), live).unwrap().channel, 36);
            assert_eq!(select(&channels, Some(100), live).unwrap().channel, 44);
            assert_eq!(select(&channels, None, live).unwrap().channel, 44);
            assert!(
                select(&channels[..1], Some(102), live)
                    .is_err_and(|e| e.kind() == io::ErrorKind::Unsupported)
            );
            channels[0].independent = Some(9);
            let best = select(&channels, Some(102), live).unwrap();
            assert_eq!((best.channel, best.role), (44, 9));
            assert_eq!(select(&channels, Some(100), live).unwrap().role, 3);
        }
    }

    #[test]
    fn only_roam_to_the_strongest_permitted_5ghz_ap_on_the_same_network() {
        let rows = [
            SOURCE,
            ":5180 MHz:42:413AFF:WPA3:02:00:00:00:00:03",
            ":5240 MHz:95:413AFF:WPA3:02:00:00:00:00:04",
            ":2412 MHz:99:413AFF:WPA3:02:00:00:00:00:05",
            ":5200 MHz:98:413AFE:WPA3:02:00:00:00:00:06",
            GOOD,
        ]
        .join("\n");
        let target = Target::select(&rows, 6135, &choices(&[1, 36, 40, 44]), None).unwrap();
        assert_eq!(target.channel, 44);
        assert_eq!(target.original, "02:00:00:00:00:01");
        assert_eq!(target.destination, "02:00:00:00:00:02");
        assert_eq!(
            Target::select(&rows, 6135, &choices(&[36]), None)
                .unwrap()
                .channel,
            36
        );
        assert!(Target::select(&rows, 6135, &choices(&[1, 40]), None).is_err());
    }

    #[test]
    fn passive_history_can_only_rank_fresh_nearby_candidates_on_a_required_roam() -> io::Result<()>
    {
        use ChannelQuality::{Degraded, Stable};
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-choices-{}", crate::hex(&salt)));
        fs::create_dir(&dir)?;
        let mut history = History::load(&dir, [2; 6], b"A:\xff", 0).unwrap();
        let neighbor = ":5180 MHz:60:413AFF:WPA3:02:00:00:00:00:03";
        let rows = |candidate: &str| format!("{SOURCE}\n{GOOD}\n{candidate}");
        let choose = |rows: &str, history: &History, stale: u32| {
            Target::select(
                rows,
                6135,
                &choices(&[1, 36, 44]),
                Some(Selection {
                    recent: &|_, mhz| (mhz != stale).then(RecentAp::default),
                    search: Search::Startup(Some(history)),
                }),
            )
            .map(|target| target.channel)
        };
        let close = rows(neighbor);
        assert_eq!(choose(&close, &history, 0)?, 44);
        history.remember(36, Stable, None);
        assert_eq!(choose(&close, &history, 0)?, 36);
        // A change of destination must also carry the role that made it
        // eligible. History must never promote an incompatible radio.
        let mut split = choices(&[36, 44]);
        let select = |channels: &[Channel]| {
            Target::select(
                &close,
                6135,
                channels,
                Some(Selection {
                    recent: &|_, _| {
                        Some(RecentAp {
                            interval: Some(102),
                        })
                    },
                    search: Search::Startup(Some(&history)),
                }),
            )
            .map(|t| (t.channel, t.role))
        };
        split[0].independent = Some(9);
        assert_eq!(select(&split)?, (36, 9));
        split[0].independent = None;
        assert_eq!(select(&split)?, (44, 3));
        assert_eq!(choose(&close, &history, 5180)?, 44);
        assert!(choose(&close, &history, 5220).is_err());
        for rejected in [
            neighbor.replace(":60:", ":59:"),
            neighbor.replace("WPA3", "WPA2"),
            neighbor.replace("413AFF", "413AFE"),
            neighbor.replace("5180", "2412"),
            neighbor.replace("5180", "5200"),
        ] {
            assert_eq!(choose(&rows(&rejected), &history, 0)?, 44);
        }
        assert_eq!(choose(&close.replace("413AFF", "414AFF"), &history, 0)?, 44);
        assert!(choose(&close.replace("6135", "5220"), &history, 0).is_err());
        history.remember(44, Stable, None);
        assert_eq!(choose(&close, &history, 0)?, 44);
        history.remember(44, Degraded, None);
        assert_eq!(choose(&close, &history, 0)?, 36);
        // Probes and the normal channel/signal checks are independent of history.
        assert_eq!(
            Target::select(&close, 6135, &choices(&[36, 44]), None)?.channel,
            44
        );
        assert_eq!(
            Target::select(
                &close,
                6135,
                &choices(&[44]),
                Some(Selection {
                    recent: &|_, _| Some(RecentAp::default()),
                    search: Search::Startup(Some(&history)),
                })
            )?
            .channel,
            44
        );
        fs::remove_dir_all(dir)
    }

    #[test]
    fn missing_ambiguous_or_changed_station_cannot_trigger_a_roam() {
        let rows = format!("{SOURCE}\n{GOOD}");
        assert!(Target::select(GOOD, 6135, &choices(&[44]), None).is_err());
        assert!(Target::select(&format!("{SOURCE}\n{rows}"), 6135, &choices(&[44]), None).is_err());
        assert!(Target::select(&rows, 6115, &choices(&[44]), None).is_err());
        assert!(
            Target::select(&rows.replace("6135", "5180"), 5180, &choices(&[44]), None).is_err()
        );
    }

    #[test]
    fn never_select_an_invalid_address_hidden_network_or_security_downgrade() {
        for row in [
            GOOD.replace("02:00:00:00:00:02", "NOT-AN-ADDRESS"),
            GOOD.replace("02:00:00:00:00:02", "00:00:00:00:00:00"),
            GOOD.replace("02:00:00:00:00:02", "ff:ff:ff:ff:ff:ff"),
            GOOD.replace("413AFF", ""),
            GOOD.replace("WPA2 WPA3", "WPA2"),
            GOOD.replace("WPA2 WPA3", "--"),
            GOOD.replace("WPA2 WPA3", "WPA30"),
        ] {
            assert!(
                Target::select(&format!("{SOURCE}\n{row}"), 6135, &choices(&[44]), None).is_err()
            );
        }
    }
}
