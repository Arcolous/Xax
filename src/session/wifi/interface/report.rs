// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Read-only capability snapshot. Project only enumerated values, never
//! serialize a netlink record, interface name, path or network identity.
use super::*;
use capabilities::ModeSupport;
use serde_json::{Value, json};

pub(in crate::session::wifi) fn report(name: &str) -> io::Result<()> {
    let result = inspect(name, None, |radio, device, _, _| build(radio, device))?;
    println!("{result}");
    Ok(())
}

pub(super) fn inspect<T>(
    name: &str,
    receiver: Option<u32>,
    project: impl FnOnce(Radio<'_>, &Path, &Nl80211, u32) -> T,
) -> io::Result<T> {
    // No station changes, scan requests, profile access or admission checks.
    // A card that cannot start is precisely when this report is useful.
    if receiver.is_none() {
        computer(name, Mode::Dedicated(None))?;
    }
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
    if let Some(expected) = receiver {
        Device::read(&device).receiver_policy(parent, expected)?;
    }
    let capabilities = project(radio, &device, &nl, parent);
    if index(&path)? != parent
        || fs::read_to_string(path.join("phy80211/index"))?.trim() != phy.to_string()
    {
        return Err(super::super::station_changed());
    }
    Ok(capabilities)
}

fn hex_id(id: Option<&str>) -> Option<String> {
    let value = id?.trim_start_matches("0x");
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

fn hardware_id(device: &Device) -> Value {
    let Some(bus) = device.bus else {
        return Value::Null;
    };
    json!({"bus":bus, "vendor":hex_id(device.vendor.as_deref()), "product":hex_id(device.product.as_deref())})
}

fn role(radio: Radio<'_>, mode: Mode, role: u32, sharing: SharedRole) -> Value {
    let support = ModeSupport::for_role(radio, mode, role);
    let reason = if let SharedRole::RequireGroupOwner(model) = sharing
        && mode.is_shared()
        && role == AP
    {
        Some(format!("{model} sharing requires P2P-GO"))
    } else if role == P2P_GO && !radio.advertises(P2P_GO) {
        Some("missing Wi-Fi Direct group owner".to_owned())
    } else {
        support.unavailable().map(str::to_owned)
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

pub(super) fn build(radio: Radio<'_>, device: &Path) -> Value {
    build_for(radio, device, Mode::Dedicated(None))
}

pub(super) fn build_for(radio: Radio<'_>, device: &Path, mode: Mode) -> Value {
    let identity = Device::read(device);
    let tx = capabilities::tx_capabilities(radio.data);
    let policy = if matches!(mode, Mode::Receiver { .. }) {
        identity.receiver_defaults()
    } else {
        identity.card_policy(tx)
    };
    let driver = identity.driver.as_deref().filter(|s| {
        s.len() <= 48
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    });
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    let firmware = fs::read_to_string(device.join("firmware_version")).ok();
    let [low, high] = capabilities::advertised_rate(radio.data, SETUP_RATE);
    let setup = plan::Setup::resolve(mode, policy, tx);
    // Evaluate the station slot and radio mask across permitted channels
    // without recording the active frequency or asking to roam.
    json!({
        "schema": 1,
        "evidence": "advertised_capabilities",
        "xax": crate::VERSION,
        "kernel": kernel.as_deref().and_then(version),
        "driver": driver,
        "hardware": hardware_id(&identity),
        "firmware": firmware.as_deref().and_then(version),
        "multiple_radios": radio.multi(),
        "monitor": radio.advertises(MONITOR),
        "monitor_tx_warning": identity.monitor_tx_warning(),
        "software_monitor": values(radio.data, SOFTWARE).any(|s| get(s, MONITOR as u16).is_some()),
        "new_station": tx.new_station,
        "ap_uapsd": tx.ap_uapsd,
        "controller_uapsd": policy.delivery == ControllerDelivery::DriverUapsd,
        "driver_selected_rates": policy.driver_rate,
        "prepare_first_pairing": policy.prepare_first_pairing,
        "retry_missed_pairing": policy.retry_missed(setup.adapt.pairing),
        "adaptive_setup": setup.adapt.delivery,
        "host_managed_timing_recovery": policy.wake_recovery,
        "adaptation": setup.adapt,
        "basic_6mbps": {"2.4GHz":low,"5GHz":high},
        "basic_rates_writable": capabilities::basic_rates_writable(radio.data),
        "dedicated_ap": role(radio, mode, AP, policy.shared_role),
        "dedicated_go": role(radio, Mode::Dedicated(None), P2P_GO, policy.shared_role),
        "shared_ap": role(radio, Mode::Independent, AP, policy.shared_role),
        "shared_go": role(radio, Mode::Independent, P2P_GO, policy.shared_role),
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
        let report = build(view, &device);
        assert_eq!(report["driver"], "rtw89_8852ce");
        assert_eq!(report["adaptation"]["pre_hello_recovery"], true);
        assert!(report["monitor_tx_warning"].is_null());
        assert_eq!(report["host_managed_timing_recovery"], true);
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
        let pci = dir.join("pci");
        fs::create_dir(&pci)?;
        std::os::unix::fs::symlink("../../bus/pci", pci.join("subsystem"))?;
        std::os::unix::fs::symlink("../../drivers/mt7921e", pci.join("driver"))?;
        fs::write(pci.join("vendor"), "0x14c3\n")?;
        fs::write(pci.join("device"), "0x0616\n")?;
        let guarded = build(view, &pci);
        assert_eq!(
            guarded["hardware"],
            json!({"bus":"pci","vendor":"14c3","product":"0616"})
        );
        assert_eq!(guarded["controller_uapsd"], false);
        assert_eq!(guarded["adaptation"]["pre_hello_recovery"], false);
        assert_eq!(guarded["host_managed_timing_recovery"], true);
        assert_eq!(
            guarded["shared_ap"]["unavailable"],
            "MT7922 sharing requires P2P-GO"
        );
        assert_eq!(guarded["shared_ap"]["channels"], json!([]));
        assert_eq!(guarded["shared_go"]["channels"], json!([36]));
        assert_eq!(guarded["dedicated_ap"], report["dedicated_ap"]);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn unsupported_cards_and_absent_identifiers_are_reportable() {
        let phy = advertise(radio(&[], true), &[STATION, AP], None);
        let report = build(profile(phy.bytes()), Path::new("/nonexistent"));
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
