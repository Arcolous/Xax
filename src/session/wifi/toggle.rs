//! The installed template's enablement links are the only saved preference.
//! list-unit-files lists templates, not necessarily their enabled instances.
use super::{interface, usb};
use std::{collections::BTreeSet, fs, io, path::Path, process::Command};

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
When enabled, Xax can reconnect your controllers through your computer’s
Wi-Fi card. Xbox adapters take priority. Unplug the last adapter and Xax
switches back to the card if it’s on and disconnected from Wi-Fi.
Input pauses during the switch. Xax keeps each gamepad available to games
for 30 seconds while the controller reconnects.

Pair your controllers on one Xbox adapter first. Automatic switching needs
one saved Xax profile and a card with AP and monitor support on channel 36.
The Wi-Fi card cannot wake the PC.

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
        let state = match state.trim() {
            "" => {
                return Err(io::Error::other(
                    String::from_utf8_lossy(&out.stderr).trim().to_owned(),
                ));
            }
            "active" if crate::watch::dongle_present(&usb::adapters()?) => {
                "standby, Xbox receiver preferred"
            }
            "active" if super::status::read(&format!("wifi:{name}")).is_ok() => {
                "serving saved controllers"
            }
            "active" => "waiting for an idle radio or starting",
            other => other,
        };
        println!("Supplemental Wi-Fi is on for {name} ({state}).");
        if state == "serving saved controllers" {
            println!("Check controllers with xax status --port wifi:{name}");
        } else if state == "failed" {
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
                && interface::computer(name, interface::Mode::Dedicated(36)).is_ok()
            {
                names.push(name.to_owned());
            }
        }
        select(names)?
    };
    if !interface::valid_name(&name) {
        return Err(io::Error::other("invalid Wi-Fi interface"));
    }
    interface::computer(&name, interface::Mode::Dedicated(36))?;
    let unit = escape(&[TEMPLATE, &name])?;
    if units.iter().any(|u| u != &unit) {
        return Err(io::Error::other(
            "another card is enabled. Run xax wifi off before changing cards",
        ));
    }
    eprintln!(
        "Warning: Xax will use {name} across reboots when no dongle is connected.\n\
         The card must be disconnected from Wi-Fi and unblocked. Network scans can\n\
         interrupt play. Xax keeps gamepads available for 30 seconds during a switch.\n\
         Requires one saved adapter profile and AP and monitor modes on channel 36.\n\
         No new pairing or PC wake in this mode. Disable with sudo xax wifi off."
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
            assert_eq!(interface::idle(&tmp)?, idle);
            assert_eq!(fs::read_to_string(switch.join("soft"))?, soft);
        }
        fs::remove_dir_all(tmp)
    }
}
