// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Systemd enablement selects the station. The mode survives turning Wi-Fi off.
//! list-unit-files lists templates, not necessarily their enabled instances.
use super::{interface, usb};
use std::{collections::BTreeSet, fs, io, path::Path, process::Command, sync::Mutex};

pub(super) const TEMPLATE: &str = "--template=xax-wifi@.service";
const SYSTEM: &str = "/etc/systemd/system";
const RUNTIME: &str = "/run/systemd/system";
const RADIO: &str = "/var/lib/xax/wifi-radio";
const DEDICATED: &str = "/var/lib/xax/wifi-dedicated";

// Share deploy.sh's lock with diagnostics so a disable or uninstall cannot
// race the final enablement check and start. Never hold it across a trial.
pub(super) fn lock_changes() -> io::Result<fs::File> {
    let lock = fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open("/run/xax-install.lock")?;
    lock.lock()?;
    Ok(lock)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Preference {
    Shared,
    Dedicated,
}

impl Preference {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Dedicated => "dedicated",
        }
    }

    fn save(self) -> io::Result<()> {
        match self {
            Self::Dedicated => {
                fs::File::create_new(DEDICATED)?;
            }
            Self::Shared => fs::remove_file(DEDICATED)?,
        }
        Ok(())
    }
}

pub(super) fn preference() -> io::Result<Preference> {
    Ok(if Path::new(DEDICATED).try_exists()? {
        Preference::Dedicated
    } else {
        Preference::Shared
    })
}

pub(super) fn set_mode(mode: Preference) -> io::Result<()> {
    let _lock = lock_changes()?;
    let old = preference()?;
    if mode != old {
        let units = enabled()?;
        if units.len() > 1 {
            return Err(io::Error::other(
                "multiple Wi-Fi services enabled. Run xax wifi off first",
            ));
        }
        mode.save()?;
        // Never start an inactive service, especially one stopped by the
        // reception guard. A running service releases its old radio first.
        if let Some(unit) = units.first()
            && let Err(e) = change("try-restart", unit, false)
        {
            old.save()?;
            return Err(e);
        }
    }
    println!("Wi-Fi mode is {}.", mode.name());
    Ok(())
}

#[derive(PartialEq, Eq)]
pub(crate) struct Settings {
    pub card: Option<String>,
    pub available: Vec<String>,
    pub mode: Preference,
}

fn waiting(link: interface::Link, mode: Preference) -> Option<&'static str> {
    match (link, mode) {
        (interface::Link::Blocked, _) => Some("the radio to be unblocked"),
        (interface::Link::Connected, Preference::Dedicated) => Some("Wi-Fi to disconnect"),
        _ => None,
    }
}

pub(crate) fn settings() -> io::Result<Settings> {
    let card = selected_card()?;
    let mode = preference()?;
    Ok(Settings {
        available: if card.is_none() { cards()? } else { Vec::new() },
        card,
        mode,
    })
}

fn configured(roots: &[&str]) -> io::Result<BTreeSet<String>> {
    let mut units = BTreeSet::new();
    for root in roots {
        let entries = match fs::read_dir(Path::new(root).join("multi-user.target.wants")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let file = entry.file_name();
            if let Some(unit) = file.to_str()
                && let Some(instance) = unit
                    .strip_prefix("xax-wifi@")
                    .and_then(|s| s.strip_suffix(".service"))
                && !instance.is_empty()
                && entry.file_type()?.is_symlink()
            {
                units.insert(unit.to_owned());
            }
        }
    }
    Ok(units)
}

pub(super) fn enabled() -> io::Result<BTreeSet<String>> {
    configured(&[SYSTEM, RUNTIME])
}

// Only the selected service participates in implicit command routing.
// A manual Wi-Fi session is always addressed by its explicit port.
pub(crate) fn automatic_port(adapters: &[usb::Adapter]) -> io::Result<Option<String>> {
    if crate::watch::dongle_present(adapters) {
        return Ok(None);
    }
    Ok(selected_card()?.map(|name| format!("wifi:{name}")))
}

fn selected_card() -> io::Result<Option<String>> {
    let units = enabled()?;
    let Some(unit) = units.first() else {
        return Ok(None);
    };
    if units.len() != 1 {
        return Err(io::Error::other(
            "multiple Wi-Fi services, specify --port wifi:INTERFACE",
        ));
    }
    // Recheck USB presence and enablement every time, but don't spawn
    // systemd-escape every second for an unchanged tray or status watch.
    static DECODED: Mutex<Option<(String, String)>> = Mutex::new(None);
    let mut decoded = DECODED.lock().unwrap();
    if let Some((previous, name)) = &*decoded
        && previous == unit
    {
        return Ok(Some(name.clone()));
    }
    let name = escape(&["--unescape", TEMPLATE, unit])?;
    if !interface::valid_name(&name) {
        return Err(io::Error::other("invalid Xax Wi-Fi service interface"));
    }
    *decoded = Some((unit.clone(), name.clone()));
    Ok(Some(name))
}

pub(super) fn escape(args: &[&str]) -> io::Result<String> {
    let out = Command::new("systemd-escape").args(args).output()?;
    if !out.status.success() {
        return Err(io::Error::other("invalid Xax Wi-Fi service name"));
    }
    Ok(String::from_utf8(out.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned())
}

fn change(action: &str, unit: &str, runtime: bool) -> io::Result<()> {
    let mut cmd = Command::new("systemctl");
    cmd.arg(action);
    if matches!(action, "enable" | "disable") {
        cmd.arg("--now");
    }
    cmd.arg(unit);
    if action == "enable" {
        // The runtime .device has no unit file. Suppress systemctl's
        // successful link report and its spurious missing-unit warning.
        cmd.arg("--quiet");
    }
    if runtime {
        cmd.arg("--runtime");
    }
    if !cmd.status()?.success() {
        return Err(io::Error::other(format!(
            "could not {action} {unit}. Check the Xax installation and administrator permissions"
        )));
    }
    Ok(())
}

pub(super) fn overview() -> io::Result<()> {
    status()?;
    println!(
        "
Xax can use your Wi-Fi card without an Xbox adapter. Plugging in an
adapter gives it priority. Games keep their gamepads for up to 30 seconds
when switching adapters and 60 seconds during shared Wi-Fi transitions.
Card wake is off by default. Check support with xax wifi probe INTERFACE.

Shared mode works independently while disconnected. With Ethernet active,
Xax may pause scans and auto-connect on the idle card during controller use.
When connected, Xax prefers 5 GHz on the same network and can use
2.4 GHz as a fallback. Sharing may interrupt Wi-Fi. A 6 GHz connection
needs a temporary move to 5 GHz. Use --dedicated to reserve an idle card.

  xax pair --wait              Pair a controller without a dongle
  xax paired                   List saved controllers
  xax unpair SLOT|DEVICE_ID    Forget a controller on the active profile

  sudo xax wifi on             Enable automatic switching across reboots
  sudo xax wifi on INTERFACE   Choose a card if you have more than one
  sudo xax wifi off            Disable automatic switching
  sudo xax wifi mode dedicated Wait for an idle card and reserve it
  sudo xax wifi mode shared    Use the card with or without Wi-Fi (default)
  xax wifi diagnose            Run guided tests and save one shareable log
  xax wifi export-timing INTERFACE  Export confirmed timing profiles as JSON
  xax wifi status              Show the current setting and service state
  xax wifi --help              See manual options, including --wifi-only"
    );
    Ok(())
}

pub(super) fn status() -> io::Result<()> {
    let units = enabled()?;
    if units.is_empty() {
        println!("Supplemental Wi-Fi is off. Xax uses Xbox adapters by default.");
        return Ok(());
    }
    let mode = preference()?;
    for unit in units {
        let name = escape(&["--unescape", TEMPLATE, &unit])?;
        let out = Command::new("systemctl")
            .args(["is-active", &unit])
            .output()?;
        let state = String::from_utf8_lossy(&out.stdout);
        let mut ready = false;
        if state.trim() == "failed"
            && Command::new("systemctl")
                .args(["show", "-p", "ExecMainStatus", "--value", &unit])
                .output()
                .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"69")
        {
            println!(
                "Supplemental Wi-Fi is enabled for {name} but stopped after Wi-Fi reception stalled."
            );
            println!(
                "Check Wi-Fi before retrying with sudo xax wifi on. Disable with sudo xax wifi off."
            );
            continue;
        }
        let state = match state.trim() {
            "" => {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                ));
            }
            "active" if crate::watch::dongle_present(&usb::adapters()?) => {
                "standby, Xbox receiver preferred".to_owned()
            }
            "active" => match super::status::read(&format!("wifi:{name}")) {
                Ok(super::status::Snapshot {
                    wifi_service: Some(state),
                    ..
                }) => {
                    format!("{}, {state}", mode.name())
                }
                Ok(snapshot) => {
                    ready = true;
                    let pairing = if snapshot.pairing {
                        ", pairing open"
                    } else {
                        ""
                    };
                    let role = if mode == Preference::Shared && snapshot.passive_channel.is_none() {
                        "shared, independent while disconnected"
                    } else {
                        mode.name()
                    };
                    format!("{role}, {} connected{pairing}", snapshot.connected)
                }
                // The unit may be active before the process binds its port.
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    let link = interface::link(&Path::new("/sys/class/net").join(&name)).ok();
                    if let Some(reason) = link.and_then(|link| waiting(link, mode)) {
                        format!("{}, waiting for {reason}", mode.name())
                    } else if link == Some(interface::Link::Connected) {
                        "Wi-Fi connected, sharing not ready".into()
                    } else if mode == Preference::Shared
                        && link == Some(interface::Link::Disconnected)
                    {
                        "Wi-Fi disconnected, independent session not ready".into()
                    } else {
                        "waiting for the card or starting".into()
                    }
                }
                Err(e) => format!("status unavailable, {e}"),
            },
            other => other.to_owned(),
        };
        println!("Supplemental Wi-Fi is on for {name} ({state}).");
        if ready {
            println!("Check controllers with xax status or pair one with xax pair --wait.");
        } else if state == "failed" || state.ends_with("not ready") {
            println!("Check the service log with journalctl -b -u '{unit}'");
        }
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

// The desktop may randomize the netdev address. Only the permanent radio
// address is stable across reconnects, including USB removal and reinsertion.
fn identity(name: &str) -> io::Result<String> {
    let mac = fs::read_to_string(format!("/sys/class/net/{name}/phy80211/macaddress"))?;
    interface::unicast_address(mac.trim())?;
    Ok(format!("{name} {}\n", mac.trim()))
}

pub(super) fn selected_radio(name: &str) -> io::Result<bool> {
    // A netdev with the same name may not even be a wireless device.
    // A missing selection or PHY must not trigger a systemd restart loop.
    let matches = fs::read_to_string(RADIO).and_then(|saved| Ok(saved == identity(name)?));
    match matches {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        result => result,
    }
}

fn clear_stall(name: &str) -> io::Result<()> {
    remove_if_present(Path::new(&format!("/run/xax-wifi-{name}/stalled")))
}

pub(super) fn off() -> io::Result<()> {
    let _lock = lock_changes()?;
    for root in [SYSTEM, RUNTIME] {
        for unit in configured(&[root])? {
            change("disable", &unit, root == RUNTIME)?;
            let name = escape(&["--unescape", TEMPLATE, &unit])?;
            if interface::valid_name(&name) {
                clear_stall(&name)?;
            }
        }
    }
    remove_if_present(Path::new(RADIO))?;
    println!("Supplemental Wi-Fi is off. Manual sessions continue until you stop them.");
    Ok(())
}

fn select(mut names: Vec<String>) -> io::Result<String> {
    names.sort();
    match names.len() {
        0 => Err(io::Error::other(
            "no managed computer Wi-Fi station found. Xbox receivers, access points and monitors are excluded",
        )),
        1 => Ok(names.remove(0)),
        _ => Err(io::Error::other(format!(
            "choose a card with xax wifi on INTERFACE. Available cards: {}",
            names.join(", ")
        ))),
    }
}

// Never offer an Xbox AP from a running manual session as the station.
fn temporary(name: &str) -> bool {
    name.strip_prefix("xax")
        .and_then(|rest| rest.strip_suffix("ap"))
        .is_some_and(|n| n.parse::<u32>().is_ok())
}

pub(super) fn cards() -> io::Result<Vec<String>> {
    let mut radios = std::collections::BTreeMap::new();
    for entry in fs::read_dir("/sys/class/net")? {
        let entry = entry?;
        let file = entry.file_name();
        if let Some(name) = file.to_str()
            && interface::valid_name(name)
            && entry.path().join("phy80211").is_dir()
            && !temporary(name)
            && let Ok((phy, index)) = interface::station_id(name)
        {
            // Present each radio once. Prefer its earliest station over
            // later virtual interfaces. Explicit station names remain valid.
            let current = radios
                .entry(phy)
                .or_insert_with(|| (index, name.to_owned()));
            if index < current.0 {
                *current = (index, name.to_owned());
            }
        }
    }
    let mut names: Vec<_> = radios.into_values().map(|(_, name)| name).collect();
    names.sort();
    Ok(names)
}

pub(super) fn on(requested: Option<&str>) -> io::Result<()> {
    let lock = lock_changes()?;
    let units = enabled()?;
    let name = if let Some(name) = requested {
        name.to_owned()
    } else if let Some(unit) = units.first() {
        escape(&["--unescape", TEMPLATE, unit])?
    } else {
        select(cards()?)?
    };
    if !interface::valid_name(&name) {
        return Err(io::Error::other("invalid Wi-Fi interface"));
    }
    if temporary(&name) {
        return Err(io::Error::other(
            "select the managed station, not the temporary Xbox AP",
        ));
    }
    interface::station_id(&name)?;
    let instance = escape(&[&name])?;
    let unit = format!("xax-wifi@{instance}.service");
    if units.iter().any(|u| u != &unit) {
        return Err(io::Error::other(
            "another card is enabled. Run xax wifi off before changing cards",
        ));
    }
    let radio = identity(&name)?;
    if !units.is_empty() && Path::new(RADIO).try_exists()? && fs::read_to_string(RADIO)? != radio {
        return Err(io::Error::other(
            "Wi-Fi hardware changed. Run xax wifi off before changing cards",
        ));
    }
    // systemd 249 can report success when only the first WantedBy link was
    // created. Catch conflicts before saving the radio or starting the unit.
    let links = [
        "multi-user.target.wants",
        &format!("sys-subsystem-net-devices-{instance}.device.wants"),
    ]
    .map(|dir| Path::new(SYSTEM).join(dir).join(&unit));
    for link in &links {
        if link.try_exists()? && !link.is_symlink() {
            return Err(io::Error::other(format!(
                "could not enable {unit}. {} already exists",
                link.display()
            )));
        }
    }
    let warning = match preference()? {
        Preference::Shared => {
            "Sharing can interrupt Wi-Fi. Xax prefers 5 GHz on the same network with 2.4 GHz as a fallback.\nSharing can temporarily move 6 GHz to 5 GHz.\nOn Ethernet, Xax may pause scans and auto-connect on a disconnected card during play.\nGames keep their gamepads for up to 60 seconds during Wi-Fi transitions."
        }
        Preference::Dedicated => {
            "Dedicated mode waits for a disconnected card. NetworkManager 1.58+ pauses scans and automatic connections while Xax uses it."
        }
    };
    eprintln!(
        "Warning: Xax will use {name} across reboots when no dongle is connected.\n\
         {warning}\n\
         Xax keeps gamepads available for up to 30 seconds when switching adapters.\n\
         Use xax pair --wait to pair without a dongle. Changes apply to the selected profile.\n\
         Disable with sudo xax wifi off."
    );
    crate::bonds::replace_state_file(Path::new(RADIO), |file| {
        use std::io::Write;
        file.write_all(radio.as_bytes())
    })?;
    clear_stall(&name)?;
    change("enable", &unit, false)?;
    for link in &links {
        if !link.is_symlink() {
            return Err(io::Error::other(format!(
                "could not enable {unit}. Missing systemd link {}",
                link.display()
            )));
        }
    }
    drop(lock);
    status()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn choose_a_card_only_when_unambiguous() {
        assert!(select(vec![]).is_err());
        assert_eq!(select(vec!["wlan0".into()]).unwrap(), "wlan0");
        let error = select(vec!["wlan1".into(), "wlan0".into()]).unwrap_err();
        assert!(error.to_string().contains("wlan0, wlan1"));
    }

    #[test]
    #[ignore = "requires XAX_TEST_WIFI on a real computer station, read-only"]
    fn linux_wifi_station_selection() -> io::Result<()> {
        let name = std::env::var("XAX_TEST_WIFI").unwrap_or_default();
        assert!(interface::valid_name(&name));
        let (phy, _) = interface::station_id(&name)?;
        let choices = cards()?;
        assert_eq!(
            choices
                .iter()
                .filter(|card| { interface::station_id(card).is_ok_and(|(radio, _)| radio == phy) })
                .count(),
            1
        );
        for suffix in ["ap", "rx"] {
            let temporary = format!("xax{phy}{suffix}");
            assert!(!choices.contains(&temporary));
            assert!(interface::station_id(&temporary).is_err());
        }
        identity(&name)?;
        Ok(())
    }

    #[test]
    fn startup_links_survive_unplug_and_busy_cards_stay_untouched() -> io::Result<()> {
        let tmp = std::env::temp_dir().join(format!("xax-wifi-toggle-{}", std::process::id()));
        let wants = tmp.join("multi-user.target.wants");
        let switch = tmp.join("phy80211/rfkill8");
        fs::create_dir_all(&wants)?;
        fs::create_dir_all(&switch)?;
        let roots = [tmp.to_str().unwrap()];
        for name in [
            "xax@usb.service",
            "xax-wifi@.service",
            "xax-wifi@wl0.socket",
        ] {
            symlink("/missing", wants.join(name))?;
        }
        assert!(configured(&roots)?.is_empty());
        symlink("/missing", wants.join("xax-wifi@wl0.service"))?;
        assert_eq!(
            configured(&roots)?,
            BTreeSet::from(["xax-wifi@wl0.service".into()])
        );
        for (carrier, soft, hard, idle) in [
            ("1", "0", "0", false),
            ("0", "1", "0", false),
            ("0", "0", "1", false),
            ("0", "0", "0", true),
        ] {
            fs::write(tmp.join("carrier"), carrier)?;
            fs::write(switch.join("soft"), soft)?;
            fs::write(switch.join("hard"), hard)?;
            assert_eq!(
                interface::link(&tmp)? == interface::Link::Disconnected,
                idle
            );
            assert_eq!(fs::read_to_string(switch.join("soft"))?, soft);
        }
        fs::remove_dir_all(tmp)
    }
}
