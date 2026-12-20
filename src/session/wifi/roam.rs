//! Scope station settings to a shared session and keep the active connection
//! through a same-network move from 6 GHz to a compatible 5 GHz access point.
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

// A probe can use cached intervals to rule out incompatible APs. Only
// an actual move requires fresh evidence and can use passive history.
struct Selection<'a> {
    recent: &'a dyn Fn(&str, u32) -> Option<RecentAp>,
    require_recent: bool,
    history: Option<&'a History>,
}

impl Target {
    fn select(
        rows: &str,
        current: u32,
        channels: &[Channel],
        live: Option<Selection<'_>>,
    ) -> io::Result<Self> {
        let from = active(rows)
            .filter(|a| a.mhz == current && (5925..=7125).contains(&a.mhz))
            .ok_or_else(|| io::Error::other("cannot identify the active 6 GHz Wi-Fi network"))?;
        // Use the binary SSID, including embedded separators and non-UTF8 bytes.
        // Do not select a weaker-only or open AP advertising the same name.
        let eligible = |ap: &Ap<'_>| {
            ap.ssid == from.ssid
                && ap.bssid != from.bssid
                && ap.signal > 0
                && !matches!(from.security.trim(), "" | "--")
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
                    "no 5 GHz access point on this network has a compatible beacon interval. The 6 GHz connection was left unchanged")
            } else {
                io::Error::other("no compatible 5 GHz access point on this network. The 6 GHz connection was left unchanged")
            })?;
        if let Some(Selection {
            require_recent,
            history,
            ..
        }) = live
        {
            // Keep the freshness requirement on the strongest viable AP.
            // A stale preferred channel must never trigger a scan.
            if require_recent && !fresh {
                return Err(io::Error::other(
                    "no recent kernel scan result for the selected 5 GHz access point",
                ));
            }
            if let Some(history) = history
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

    pub fn find(
        name: &str,
        parent: u32,
        current: u32,
        channels: &[Channel],
        refresh: bool,
        history: Option<&History>,
    ) -> io::Result<Self> {
        if channels.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "no permitted 5 GHz channel supports sharing. The 6 GHz connection was left unchanged",
            ));
        }
        let rows = access_points(name, false)?;
        if !refresh {
            // The read-only probe never requires scan privileges or initiates
            // a scan. Use cached intervals only when they affect the role.
            let cache = channels
                .iter()
                .any(|c| c.independent != Some(c.role))
                .then(|| recent_aps(parent).ok())
                .flatten();
            return Self::select(
                &rows,
                current,
                channels,
                cache.as_ref().map(|recent| Selection {
                    recent,
                    require_recent: false,
                    history: None,
                }),
            );
        }
        let choose = |rows: &str, recent: &dyn Fn(&str, u32) -> Option<RecentAp>| {
            Self::select(
                rows,
                current,
                channels,
                Some(Selection {
                    recent,
                    require_recent: true,
                    history,
                }),
            )
        };
        match choose(&rows, &recent_aps(parent)?) {
            Err(e) if e.kind() != io::ErrorKind::Unsupported => {
                let rows = access_points(name, true)?;
                choose(&rows, &recent_aps(parent)?)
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
fn activation(name: &str) -> io::Result<Option<String>> {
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

pub(super) struct SharedConnection {
    name: String,
    changes: Changes,
    target: Option<Target>,
    armed: bool,
    restore_on_exit: bool,
}

impl SharedConnection {
    pub fn start(
        name: &str,
        parent: u32,
        phy: u32,
        target: Option<Target>,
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
            let fixed = nmcli(&[
                "-g",
                "802-11-wireless.bssid",
                "connection",
                "show",
                "apath",
                &activation_path,
            ])?;
            if !fixed.is_empty() {
                return Err(io::Error::other(
                    "the active Wi-Fi profile requires a specific access point",
                ));
            }
            let network = Network::active(name)?;
            if active(&station_aps(name, parent)?).is_none_or(|ap| ap.bssid != to.original)
                || activation(name)?.as_ref() != Some(&activation_path)
            {
                return Err(io::Error::other("Wi-Fi changed before sharing could start"));
            }
            Some(network)
        } else {
            None
        };
        let mut guard = SharedConnection {
            name: name.to_owned(),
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
            if let Err(error) = guard.move_to(network, &to.destination) {
                if super::is_station_change(&error) {
                    // No overrides were applied. Leave the AP chosen by
                    // NetworkManager alone, including during Drop.
                    guard.target = None;
                }
                return Err(error);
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

    // Called on the watcher thread, only when the first controller becomes
    // ready or the last one leaves. Never change a saved network profile.
    pub fn set_playing(&mut self, playing: bool) -> io::Result<()> {
        if playing == self.changes.bgscan.is_some() || !self.changes.same_station(&self.name)? {
            return Ok(());
        }
        if !playing {
            self.changes.restore_scans()?;
            self.changes.bgscan = None;
            return self.changes.record(&self.name);
        }

        let network = match &self.changes.network {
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
        self.changes.bgscan = Some(network);
        if let Err(e) = self.changes.record(&self.name) {
            self.changes.bgscan = None;
            return Err(e);
        }
        self.changes
            .bgscan
            .as_ref()
            .unwrap()
            .set("bgscan", PLAY_SCAN)?;
        println!("Deferred periodic Wi-Fi scans during play. Weak-signal roaming remains enabled.");
        Ok(())
    }

    fn move_to(&self, network: &Network, bssid: &str) -> io::Result<()> {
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
            // Only a startup roam may yield to another compatible AP.
            // A return roam must still reach the exact original BSSID.
            let alternate = self.target.as_ref().is_some_and(|target| {
                bssid == target.destination
                    && ap.bssid != bssid
                    && ap.bssid != target.original
                    && xbox_channel(ap.mhz).is_some()
            });
            if (ap.bssid == bssid || alternate)
                && busctl(&[
                    "get-property",
                    &network.owner,
                    &network.interface,
                    IFACE,
                    "State",
                ])? == r#"s "completed""#
            {
                if alternate {
                    // Recheck activation, hardware permissions and the
                    // station's actual channel through normal shared setup.
                    println!(
                        "Wi-Fi settled on {} MHz. Checking that connection for sharing.",
                        ap.mhz
                    );
                    return Err(super::station_changed());
                }
                if !self.changes.same_station(&self.name)? || !network.matches(false)? {
                    return Err(io::Error::other("Wi-Fi connection changed during roam"));
                }
                return Ok(());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Wi-Fi did not complete the requested roam",
        ))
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
        self.move_to(network, &target.original)?;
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
        let mut shared = SharedConnection::start(name, 23, 5, None)?.unwrap();
        let network = Network::active(name)?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        shared.set_playing(true)?;
        assert!(network.has_scan(PLAY_SCAN)?);
        let state: Changes = serde_json::from_slice(&fs::read(&file)?)?;
        assert!(state.bgscan.is_some() && state.network.is_none());
        shared.set_playing(false)?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        shared.set_playing(true)?;
        shared.prepare_wake()?;
        assert!(network.has_scan(NORMAL_SCAN)?);
        assert!(!file.try_exists()?);
        // Losing carrier must restore the scan interval even though the
        // controller AP and monitor remain live and no activation exists.
        let mut shared = SharedConnection::start(name, 23, 5, None)?.unwrap();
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
        let mut shared = SharedConnection::start(name, 23, 5, None)?.unwrap();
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
        let result = SharedConnection::start(name, 23, 5, Some(target));
        assert!(result.as_ref().is_err_and(super::super::is_station_change));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert_eq!(
            xbox_channel(active(&station_aps(name, 23)?).unwrap().mhz),
            Some(6)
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
        for refresh in [false, true] {
            assert!(
                Target::find("", 0, 6135, &[], refresh, None)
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
                    require_recent: live,
                    history: None,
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
                    require_recent: true,
                    history: Some(history),
                }),
            )
            .map(|target| target.channel)
        };
        let close = rows(neighbor);
        assert_eq!(choose(&close, &history, 0)?, 44);
        history.remember(36, Stable);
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
                    require_recent: true,
                    history: Some(&history),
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
        history.remember(44, Stable);
        assert_eq!(choose(&close, &history, 0)?, 44);
        history.remember(44, Degraded);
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
                    require_recent: true,
                    history: Some(&history),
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
