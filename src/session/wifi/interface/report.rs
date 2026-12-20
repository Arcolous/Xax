//! Read-only capability snapshot. Project only enumerated values, never
//! serialize a netlink record, interface name, path or network identity.
use super::*;
use capabilities::ModeSupport;
use serde_json::{Value, json};

fn hex_id(path: &Path, file: &str) -> Option<String> {
    let contents = fs::read_to_string(path.join(file)).ok()?;
    let value = contents.trim().trim_start_matches("0x");
    (value.len() == 4 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn version(contents: &str) -> Option<&str> {
    let version = contents.trim().split('-').next()?;
    let mut parts = version.split('.');
    ((2..=4).contains(&parts.clone().count())
        && parts.all(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit())))
    .then_some(version)
}

fn hardware_id(device: &Path) -> Value {
    // USB interface attributes and the product IDs live one level apart.
    let bus = device.join("subsystem").read_link().ok();
    let ids = match bus
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
    {
        Some("pci") => Some(("pci", device, "vendor", "device")),
        Some("usb") => device.parent().map(|p| ("usb", p, "idVendor", "idProduct")),
        _ => None,
    };
    let Some((bus, path, vendor, model)) = ids else {
        return Value::Null;
    };
    json!({"bus":bus, "vendor":hex_id(path, vendor), "product":hex_id(path, model)})
}

fn role(radio: Radio<'_>, mode: Mode, role: u32, mt7922: bool) -> Value {
    let support = ModeSupport::for_role(radio, mode, role);
    let reason = if mt7922 && mode.is_shared() && role == AP {
        Some("MT7922 sharing requires P2P-GO")
    } else if role == P2P_GO && !radio.advertises(P2P_GO) {
        Some("missing Wi-Fi Direct group owner")
    } else {
        support.unavailable()
    };
    let mut channels = Vec::new();
    let mut matching = Vec::new();
    if reason.is_none() {
        for &ch in radio.channels {
            let view = Radio {
                channels: std::slice::from_ref(&ch),
                ..radio
            };
            match view.support(mode, role, 1) {
                Sharing::Unsupported => continue,
                Sharing::MatchBeacon if mode.is_shared() => matching.push(ch),
                _ => (),
            }
            channels.push(ch);
        }
    }
    channels.sort_unstable();
    matching.sort_unstable();
    json!({"unavailable": reason, "channels": channels, "requires_matching_beacon": matching})
}

pub(super) fn build(radio: Radio<'_>, device: &Path, mt7922: bool) -> Value {
    let link = device.join("driver").read_link().ok();
    let driver = link
        .as_deref()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .filter(|s| {
            s.len() <= 48
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    let firmware = fs::read_to_string(device.join("firmware_version")).ok();
    let [low, high] = capabilities::basic_rates(radio.data);
    // Evaluate the station slot and radio mask across permitted channels
    // without recording the active frequency or asking to roam.
    json!({
        "schema": 1,
        "evidence": "advertised_capabilities",
        "xax": env!("CARGO_PKG_VERSION"),
        "kernel": kernel.as_deref().and_then(version),
        "driver": driver,
        "hardware": hardware_id(device),
        "firmware": firmware.as_deref().and_then(version),
        "multiple_radios": radio.multi(),
        "monitor": radio.advertises(MONITOR),
        "software_monitor": values(radio.data, SOFTWARE).any(|s| get(s, MONITOR as u16).is_some()),
        "new_station": capabilities::station_tx(radio.data),
        "basic_6mbps": {"2.4GHz":low,"5GHz":high},
        "dedicated_ap": role(radio, Mode::Dedicated(None), AP, mt7922),
        "shared_ap": role(radio, Mode::Independent, AP, mt7922),
        "shared_go": role(radio, Mode::Independent, P2P_GO, mt7922),
    })
}

#[cfg(test)]
mod tests {
    use super::super::{
        capabilities::tests::advertise,
        tests::{combination, profile, radio},
    };
    use super::*;

    #[test]
    fn report_only_includes_sanitized_metadata_and_advertised_roles() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-report-XXXXXX")?;
        let device = dir.join("private-serial");
        fs::create_dir(&device)?;
        std::os::unix::fs::symlink("../../private-path/rtw89_8852ce", device.join("driver"))?;
        std::os::unix::fs::symlink("../../bus/usb", device.join("subsystem"))?;
        fs::write(dir.join("idVendor"), "0BDA\n")?;
        fs::write(dir.join("idProduct"), "1234\n")?;
        fs::write(dir.join("serial"), "private-serial")?;
        fs::write(device.join("firmware_version"), "1.2.30-private-build")?;
        let mut combo = combination(&[(1, &[STATION]), (1, &[AP, P2P_GO])], 2, 1);
        combo.put(3, &[]);
        let mut phy = advertise(
            radio(&[&combo], true),
            &[STATION, MONITOR, AP, P2P_GO],
            None,
        );
        phy.put(2, b"private-wiphy");
        let mut station = Attributes::default();
        station.put(SSID, b"private-ssid");
        station.put(MAC, &[1, 2, 3, 4, 5, 6]);
        station.put(IFNAME, b"private-interface");
        station.number(FREQ, 5180);
        let view = Radio {
            station: station.bytes(),
            ..profile(phy.bytes())
        };
        let report = build(view, &device, false);
        assert_eq!(report["driver"], "rtw89_8852ce");
        assert_eq!(
            report["hardware"],
            json!({"bus":"usb","vendor":"0bda","product":"1234"})
        );
        assert_eq!(report["firmware"], "1.2.30");
        assert_eq!(report["shared_ap"]["requires_matching_beacon"], json!([36]));
        assert_eq!(report["dedicated_ap"]["channels"], json!([36]));
        for secret in ["private", "5180", "01:02:03:", "[1,2,3,4,5,6]"] {
            assert!(!report.to_string().contains(secret));
        }
        let guarded = build(view, &device, true);
        assert_eq!(guarded["shared_ap"]["channels"], json!([]));
        assert_eq!(guarded["shared_go"]["channels"], json!([36]));
        assert_eq!(guarded["dedicated_ap"], report["dedicated_ap"]);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn unsupported_cards_and_absent_identifiers_are_reportable() {
        let phy = advertise(radio(&[], true), &[STATION, AP], None);
        let report = build(profile(phy.bytes()), Path::new("/nonexistent"), false);
        assert!(report["hardware"].is_null());
        assert!(report["firmware"].is_null());
        assert!(report["driver"].is_null());
        assert_eq!(report["monitor"], false);
        assert_eq!(report["software_monitor"], true);
        assert_eq!(
            report["dedicated_ap"]["unavailable"],
            "missing monitor mode"
        );
        assert_eq!(report["dedicated_ap"]["channels"], json!([]));
        for input in [
            "1.2.3\nname",
            "a.b",
            "aa:bb:cc:dd:ee:ff",
            "1..2",
            "1234567890",
        ] {
            assert_eq!(version(input), None);
        }
    }
}
