//! The installed template's enablement links are the only saved preference.
//! list-unit-files lists templates, not necessarily their enabled instances.
use super::{interface, usb};
use std::{collections::BTreeSet, fs, io, path::Path, process::Command, sync::Mutex};

const TEMPLATE: &str = "--template=xax-wifi@.service";
const SYSTEM: &str = "/etc/systemd/system";
const RUNTIME: &str = "/run/systemd/system";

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

fn enabled() -> io::Result<BTreeSet<String>> {
    configured(&[SYSTEM, RUNTIME])
}

// Only the selected service participates in implicit command routing.
// A manual Wi-Fi session is always addressed by its explicit port.
pub(crate) fn automatic_port(adapters: &[usb::Adapter]) -> io::Result<Option<String>> {
    if crate::watch::dongle_present(adapters) {
        return Ok(None);
    }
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
    if let Some((previous, port)) = &*decoded
        && previous == unit
    {
        return Ok(Some(port.clone()));
    }
    let name = escape(&["--unescape", TEMPLATE, unit])?;
    if !interface::valid_name(&name) {
        return Err(io::Error::other("invalid Xax Wi-Fi service interface"));
    }
    let port = format!("wifi:{name}");
    *decoded = Some((unit.clone(), port.clone()));
    Ok(Some(port))
}

fn escape(args: &[&str]) -> io::Result<String> {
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
    cmd.args([action, "--now", unit]);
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
adapter gives it priority. Games keep their gamepads for 30 seconds
while controllers reconnect. Card wake is off by default. Check experimental
wake support with xax wifi probe INTERFACE.

Xax shares a compatible connection or uses the disconnected card.
Sharing may interrupt Wi-Fi and can temporarily move a 6 GHz connection
to 5 GHz on the same network. NetworkManager 1.58+ pauses scans and
automatic connections on a disconnected card while Xax uses it.

  xax pair --wait              Pair a controller without a dongle
  xax paired                   List saved controllers
  xax unpair SLOT|DEVICE_ID    Forget a controller on the active profile

  sudo xax wifi on             Enable automatic switching across reboots
  sudo xax wifi on INTERFACE   Choose a card if you have more than one
  sudo xax wifi off            Disable automatic switching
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
            "active" => {
                let station = Path::new("/sys/class/net").join(&name);
                match (
                    super::status::read(&format!("wifi:{name}")),
                    interface::link(&station),
                ) {
                    (Ok(snapshot), link) => {
                        ready = true;
                        let mode = if matches!(link, Ok(interface::Link::Connected)) {
                            "shared"
                        } else {
                            "dedicated"
                        };
                        let pairing = if snapshot.pairing {
                            ", pairing open"
                        } else {
                            ""
                        };
                        format!("{mode}, {} connected{pairing}", snapshot.connected)
                    }
                    (_, Ok(interface::Link::Blocked)) => {
                        "waiting for the radio to be unblocked".into()
                    }
                    (_, Ok(interface::Link::Connected)) => {
                        "Wi-Fi connected, sharing not ready".into()
                    }
                    _ => "waiting for the card or starting".into(),
                }
            }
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

pub(super) fn off() -> io::Result<()> {
    for root in [SYSTEM, RUNTIME] {
        for unit in configured(&[root])? {
            change("disable", &unit, root == RUNTIME)?;
        }
    }
    println!("Supplemental Wi-Fi is off. Manual sessions continue until you stop them.");
    Ok(())
}

fn select(mut names: Vec<String>) -> io::Result<String> {
    names.sort();
    match names.len() {
        0 => Err(io::Error::other(
            "no computer Wi-Fi card found. Xbox receivers are excluded",
        )),
        1 => Ok(names.remove(0)),
        _ => Err(io::Error::other(format!(
            "choose a card with xax wifi on INTERFACE. Available cards: {}",
            names.join(", ")
        ))),
    }
}

pub(super) fn on(requested: Option<&str>) -> io::Result<()> {
    let units = enabled()?;
    let name = if let Some(name) = requested {
        name.to_owned()
    } else if let Some(unit) = units.first() {
        escape(&["--unescape", TEMPLATE, unit])?
    } else {
        let mut names = Vec::new();
        for entry in fs::read_dir("/sys/class/net")? {
            let entry = entry?;
            let file = entry.file_name();
            if let Some(name) = file.to_str()
                && interface::valid_name(name)
                && entry.path().join("phy80211").is_dir()
                && fs::read_to_string(entry.path().join("type"))?.trim() == "1"
                && interface::computer(name, interface::Mode::Dedicated(None)).is_ok()
            {
                names.push(name.to_owned());
            }
        }
        select(names)?
    };
    if !interface::valid_name(&name) {
        return Err(io::Error::other("invalid Wi-Fi interface"));
    }
    interface::computer(&name, interface::Mode::Dedicated(None))?;
    let unit = escape(&[TEMPLATE, &name])?;
    if units.iter().any(|u| u != &unit) {
        return Err(io::Error::other(
            "another card is enabled. Run xax wifi off before changing cards",
        ));
    }
    eprintln!(
        "Warning: Xax will use {name} across reboots when no dongle is connected.\n\
         Sharing can interrupt Wi-Fi and temporarily move 6 GHz to 5 GHz on the same network.\n\
         On a disconnected card, NetworkManager 1.58+ pauses scans and automatic connections.\n\
         Xax keeps gamepads available for 30 seconds during a switch.\n\
         Use xax pair --wait to pair without a dongle. Changes apply to the selected profile.\n\
         Disable with sudo xax wifi off."
    );
    change("enable", &unit, false)?;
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
