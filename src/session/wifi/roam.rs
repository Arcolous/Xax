//! Scope station settings to a shared session and keep the active connection
//! through a same-network move from 6 GHz to a compatible 5 GHz access point.
use super::{
    interface::{frequency, index, powersave, recent_ap},
    nm::{marker, nmcli},
};
use std::{
    fs, io,
    os::unix::process::CommandExt,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

const SUPPLICANT: &str = "fi.w1.wpa_supplicant1";
const ROOT: &str = "/fi/w1/wpa_supplicant1";
const IFACE: &str = "fi.w1.wpa_supplicant1.Interface";

fn busctl(args: &[&str]) -> io::Result<String> {
    let result = Command::new("/usr/bin/busctl")
        .args(["--system", "--auto-start=no", "--timeout=3"])
        .args(args)
        .process_group(0)
        .output()?;
    if !result.status.success() {
        let action = match args.first() {
            Some(&"set-property") => "set the temporary access point restriction",
            Some(&"call") if args.get(4) == Some(&"Roam") => "request the Wi-Fi roam",
            _ => "check the active Wi-Fi connection",
        };
        return Err(io::Error::other(format!(
            "wpa_supplicant could not {action}"
        )));
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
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

pub(super) struct Target {
    original: String,
    original_mhz: u32,
    destination: String,
    pub channel: u8,
}

impl Target {
    fn select(rows: &str, current: u32, channels: &[u8]) -> io::Result<Self> {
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
        let channel = |mhz| {
            channels
                .iter()
                .copied()
                .find(|&c| c >= 36 && frequency(c) == mhz)
        };
        let (channel, to) = rows.lines().filter_map(parse)
            .filter(eligible)
            .filter_map(|ap| Some((channel(ap.mhz)?, ap)))
            .max_by_key(|(_, ap)| ap.signal)
            .ok_or_else(|| io::Error::other(
                "no compatible 5 GHz access point on this network. The 6 GHz connection was left unchanged"
            ))?;
        Ok(Self {
            original: from.bssid.into(),
            original_mhz: current,
            destination: to.bssid.into(),
            channel,
        })
    }

    pub fn find(
        name: &str,
        parent: u32,
        current: u32,
        channels: &[u8],
        refresh: bool,
    ) -> io::Result<Self> {
        let cached = Self::select(&access_points(name, false)?, current, channels);
        if !refresh {
            return cached;
        }
        let recent = |t: &Self| recent_ap(parent, &t.destination, frequency(t.channel));
        if let Ok(target) = cached
            && recent(&target)?
        {
            return Ok(target);
        }
        let target = Self::select(&access_points(name, true)?, current, channels)?;
        if !recent(&target)? {
            return Err(io::Error::other(
                "no recent kernel scan result for the selected 5 GHz access point",
            ));
        }
        Ok(target)
    }
}

// Bind all requests to one supplicant process. Its object paths can be
// recycled when the daemon restarts.
#[derive(serde::Serialize, serde::Deserialize)]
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

    fn restrict(&self, bssid: &str) -> io::Result<()> {
        // Update one in-memory field. Never request the full dictionary,
        // which can include credentials, or write a saved connection.
        busctl(&[
            "set-property",
            &self.owner,
            &self.path,
            "fi.w1.wpa_supplicant1.Network",
            "Properties",
            "a{sv}",
            "1",
            "bssid",
            "s",
            bssid,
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

fn current(name: &str, parent: u32) -> io::Result<Option<String>> {
    if index(&Path::new("/sys/class/net").join(name))? != parent {
        return Err(io::Error::other("Wi-Fi station identity changed"));
    }
    Ok(active(&access_points(name, false)?).map(|ap| ap.bssid.to_owned()))
}

// Only record the settings that need releasing. A crashed service must
// remove its temporary restriction without initiating another roam.
#[derive(serde::Serialize, serde::Deserialize)]
struct Changes {
    parent: u32,
    phy: u32,
    activation: String,
    network: Option<Network>,
    power_save: bool,
}

impl Changes {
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
        let result = self.unpin();
        if self.power_save {
            powersave::set(self.parent, self.phy, true)?;
            println!("Restored Wi-Fi power saving.");
        }
        result.map(|released| same_activation && released)
    }

    fn unpin(&self) -> io::Result<bool> {
        if let Some(network) = &self.network {
            if !network.matches(true)? {
                return Ok(false);
            }
            match network.restrict("any") {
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

pub(super) struct SharedConnection<'a> {
    name: &'a str,
    changes: Changes,
    target: Option<Target>,
    armed: bool,
    restore_on_exit: bool,
}

impl<'a> SharedConnection<'a> {
    pub fn start(
        name: &'a str,
        parent: u32,
        phy: u32,
        target: Option<Target>,
    ) -> io::Result<Option<Self>> {
        // A previous session may have failed to clean up on dongle handoff.
        // Do not overwrite its recovery record while the watcher stays up.
        restore_service(name)?;
        // Direct sharing also works without NetworkManager. Only change
        // station settings when we can identify the active connection.
        let active = match activation(name) {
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
                &active,
            ])?;
            if !fixed.is_empty() {
                return Err(io::Error::other(
                    "the active Wi-Fi profile requires a specific access point",
                ));
            }
            let network = Network::active(name)?;
            if current(name, parent)?.as_deref() != Some(&to.original)
                || activation(name)?.as_ref() != Some(&active)
            {
                return Err(io::Error::other("Wi-Fi changed before sharing could start"));
            }
            Some(network)
        } else {
            None
        };
        let mut guard = SharedConnection {
            name,
            changes: Changes {
                parent,
                phy,
                activation: active,
                network,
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
            guard.move_to(network, &to.destination)?;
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
        if guard.changes.network.is_none() && !guard.changes.power_save {
            return Ok(None);
        }
        if !guard.changes.same_station(name)? {
            return Err(io::Error::other("Wi-Fi changed before sharing could start"));
        }
        if let (Some(to), Some(network)) = (&guard.target, &guard.changes.network)
            && (!network.matches(false)?
                || current(name, parent)?.as_deref() != Some(&to.destination))
        {
            return Err(io::Error::other("Wi-Fi changed after roaming"));
        }
        if let Some(file) = marker(name, "shared") {
            let temp = file.with_extension("tmp");
            fs::write(&temp, serde_json::to_vec(&guard.changes)?)?;
            fs::rename(temp, file)?;
        }
        guard.armed = true;
        if let (Some(to), Some(network)) = (&guard.target, &guard.changes.network) {
            network.restrict(&to.destination)?;
            println!("Holding the selected 5 GHz access point for this session.");
        }
        if guard.changes.power_save {
            powersave::set(parent, phy, false)?;
            println!("Paused Wi-Fi power saving for this session.");
        }
        Ok(Some(guard))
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
            if current(self.name, self.changes.parent)?.as_deref() == Some(bssid)
                && busctl(&[
                    "get-property",
                    &network.owner,
                    &network.interface,
                    IFACE,
                    "State",
                ])? == r#"s "completed""#
            {
                if !self.changes.same_station(self.name)? || !network.matches(false)? {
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
        self.restore_on_exit =
            !suppress_return && !result.as_ref().is_err_and(super::reception_stalled);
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
        if self.armed {
            if !self.changes.release(self.name)? {
                return Err(io::Error::other("Wi-Fi connection changed before suspend"));
            }
            if let Some(path) = marker(self.name, "shared") {
                fs::remove_file(path)?;
            }
            self.armed = false;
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
        if std::mem::take(&mut self.armed) {
            if !self.changes.release(self.name)? {
                self.restore_on_exit = false;
            }
            if let Some(path) = marker(self.name, "shared") {
                fs::remove_file(path)?;
            }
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
                && self.changes.same_station(self.name)?
                && network.matches(false)?
                && current(self.name, self.changes.parent)?.as_deref() == Some(&target.destination))
        };
        if !unchanged()? {
            return Ok(());
        }
        let recent = || recent_ap(self.changes.parent, &target.original, target.original_mhz);
        if !recent()? {
            // A forced roam to an expired BSS can disconnect an otherwise
            // healthy station. All Xbox interfaces and overrides are gone
            // before refreshing, and a scan can itself change the station.
            access_points(self.name, true)?;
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

impl Drop for SharedConnection<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("Cannot restore the original Wi-Fi settings: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The SSID bytes include both ':' and non-UTF-8 data.
    const SOURCE: &str = "*:6135 MHz:97:413AFF:WPA3:02:00:00:00:00:01";
    const GOOD: &str = ":5220 MHz:65:413AFF:WPA2 WPA3:02:00:00:00:00:02";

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
        assert!(recent_ap(parent, ap.bssid, ap.mhz)?);
        assert!(!recent_ap(parent, ap.bssid, 0)?);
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
            name: "test",
            changes: Changes {
                parent: 3,
                phy: 0,
                activation: String::new(),
                network: None,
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
        let target = Target::select(&rows, 6135, &[1, 36, 40, 44]).unwrap();
        assert_eq!(target.channel, 44);
        assert_eq!(target.original, "02:00:00:00:00:01");
        assert_eq!(target.destination, "02:00:00:00:00:02");
        assert_eq!(Target::select(&rows, 6135, &[36]).unwrap().channel, 36);
        assert!(Target::select(&rows, 6135, &[1, 40]).is_err());
    }

    #[test]
    fn missing_ambiguous_or_changed_station_cannot_trigger_a_roam() {
        let rows = format!("{SOURCE}\n{GOOD}");
        assert!(Target::select(GOOD, 6135, &[44]).is_err());
        assert!(Target::select(&format!("{SOURCE}\n{rows}"), 6135, &[44]).is_err());
        assert!(Target::select(&rows, 6115, &[44]).is_err());
        assert!(Target::select(&rows.replace("6135", "5180"), 5180, &[44]).is_err());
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
            assert!(Target::select(&format!("{SOURCE}\n{row}"), 6135, &[44]).is_err());
        }
    }
}
