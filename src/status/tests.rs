use super::*;
use serde_json::{Value, json};

fn parse(args: &str) -> Option<Options> {
    Options::parse(args.split_whitespace())
}

#[test]
fn flags_are_order_independent_and_slots_are_bounded() {
    for invalid in [
        "0",
        "17",
        "256",
        "-1",
        "1 2",
        "--port",
        "--port --json",
        "--port a --port b",
        "--watch --watch",
        "--json --json",
        "--other",
    ] {
        assert!(parse(invalid).is_none(), "{invalid}");
    }
    let o = parse("--json 16 --port 1-2.3 --watch").unwrap();
    assert!(o.json && o.watch);
    assert_eq!(o.slot, Some(16));
    assert_eq!(o.port.as_deref(), Some("1-2.3"));
}

fn adapter(port: &str) -> usb::Adapter {
    usb::Adapter {
        port: port.into(),
        pid: "02fe".into(),
        node: Default::default(),
        driver: None,
    }
}

fn snapshot() -> Snapshot {
    let devices = [1, 2].map(|slot| {
        json!({
            "rumble_enabled": slot == 1,
            "slot": slot, "index": 0, "name": format!("Example \"Pad\" {slot}"),
            "event_path": format!("/dev/input/event{slot}"),
            "encrypted": true, "authentication": 2, "state": "connected",
            "associated_seconds": if slot == 1 { 32 } else { 4980 },
            "profile": if slot == 1 { 3 } else { 0 },
            "signal_dbm": (slot == 2).then_some(-51),
            "last_activity_seconds_ago": (slot == 2).then_some(75),
            "capabilities": {
                "rumble": true, "paddles": true, "share": false,
                "wheel_force": false, "flight_leds": false
            },
            "vendor_id": "045e", "product_id": "0b00", "firmware": "5.23.0.0",
            "battery": {
                "percent": 50, "estimated": true, "charging": true,
                "charge_error": false, "rechargeable": true
            },
            "accessories": [{
                "index": 2, "name": "Headset", "control_id": format!("42.{slot}.2"),
                "vendor_id": "045e", "product_id": "0111", "firmware": "1.0.0.0",
                "audio": {"microphone": true, "playback": false}
            }]
        })
    });
    serde_json::from_value(json!({
        "global_rumble": true, "pairing": true, "pairing_seconds": 12, "connected": 2, "devices": devices
    }))
    .unwrap()
}

#[test]
fn reads_snapshots_from_drivers_before_rumble_settings() {
    let mut old = serde_json::to_value(snapshot()).unwrap();
    old.as_object_mut().unwrap().remove("global_rumble");
    for device in old["devices"].as_array_mut().unwrap() {
        device.as_object_mut().unwrap().remove("rumble_enabled");
    }
    let view: Snapshot = serde_json::from_value(old).unwrap();
    assert!(view.global_rumble && view.devices.iter().all(|d| d.rumble_enabled));
}

#[test]
fn slot_details_and_watch_output_keep_adapter_boundaries() -> io::Result<()> {
    let mut o = parse("2 --watch").unwrap();
    let adapters = || vec![adapter("1-1"), adapter("1-2"), adapter("1-3")];
    let read = |port: &str| {
        if port == "1-2" {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        let mut view = snapshot();
        view.devices[1].nickname = Some("Blue Pad".into());
        Ok(view)
    };
    let mut out = Vec::new();
    o.write(&mut out, false, adapters(), read)?;
    let text = String::from_utf8(out).unwrap();
    for field in [
        "12s left",
        "Global rumble on",
        "Rumble off",
        "[2] Blue Pad - Example \"Pad\" 2",
        "5.23.0.0",
        "Device ID    045e:0b00",
        "Input        /dev/input/event2",
        "Device ID    045e:0111",
        "Profile      Default",
        "Signal       ~-51 dBm",
        "Last input   1m 15s ago",
        "~50%",
        "charging",
        "1h 23m",
        "Microphone active",
        "Playback inactive",
        "GIP v2",
        "Status unavailable",
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
    assert_eq!(text.matches("42.2.2").count(), 2);
    assert!(!text.contains("42.1.2") && !text.contains('\x1b'));
    let mut out = Vec::new();
    o.write(&mut out, true, adapters(), read)?;
    assert!(out.starts_with(b"\x1b[H"));
    o.json = true;
    out.clear();
    o.write(&mut out, true, adapters(), read)?;
    o.write(&mut out, true, vec![], read)?;
    let lines = String::from_utf8(out).unwrap();
    let frames: Vec<Value> = lines
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[1], json!({"adapters":[]}));
    let a = &frames[0]["adapters"];
    assert_eq!(a[1]["online"], false);
    assert!(a[1]["error"].is_string());
    assert_eq!(a[0]["connected"], 2);
    assert_eq!(a[0]["devices"].as_array().unwrap().len(), 1);
    let d = &a[0]["devices"][0];
    assert_eq!(a[0]["global_rumble"], true);
    assert_eq!(d["rumble_enabled"], false);
    assert_eq!(d["capabilities"]["rumble"], true);
    assert_eq!(d["name"], "Example \"Pad\" 2");
    assert_eq!(d["nickname"], "Blue Pad");
    assert_eq!(d["event_path"], "/dev/input/event2");
    assert_eq!(d["battery"]["estimated"], true);
    assert_eq!(d["signal_dbm"], -51);
    assert_eq!(d["profile"], 0);
    assert_eq!(d["last_activity_seconds_ago"], 75);
    assert_eq!(d["accessories"][0]["control_id"], "42.2.2");
    assert_eq!(a[2]["port"], "1-3");
    Ok(())
}

#[test]
fn pairing_result_is_visible_after_the_device_leaves() -> io::Result<()> {
    let read = |_: &str| {
        let mut view = snapshot();
        view.pairing = false;
        view.pairing_seconds = 0;
        view.connected = 0;
        view.devices.clear();
        view.pairing_feedback = Some(PairingFeedback::Paired {
            name: "Gamepad".into(),
            slot: 2,
        });
        Ok(view)
    };
    let mut out = Vec::new();
    Options::default().write(&mut out, false, vec![adapter("1-3")], read)?;
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("Paired Gamepad in slot 2.")
    );
    assert_eq!(
        serde_json::to_value(read("1-3")?)?["pairing_feedback"],
        json!({"state": "paired", "name": "Gamepad", "slot": 2})
    );
    Ok(())
}

#[test]
fn port_filter_skips_unrelated_sockets_and_keeps_empty_slots() {
    let o = parse("--port 1-2 3").unwrap();
    let mut out = Vec::new();
    o.write(
        &mut out,
        false,
        vec![adapter("1-1"), adapter("1-2")],
        |port| {
            assert_eq!(port, "1-2");
            Ok(snapshot())
        },
    )
    .unwrap();
    assert!(String::from_utf8(out).unwrap().contains("Slot 3 is empty"));
}

#[test]
fn summary_keeps_one_row_per_device_and_detail_fits_a_terminal() -> io::Result<()> {
    let mut out = Vec::new();
    let read = |_: &str| {
        let mut view = snapshot();
        view.devices[1].endpoint.name = "Gamepad (045e:0b00)".into();
        view.devices[1].accessories[0] = Endpoint {
            index: 3,
            name: "Accessory".into(),
            ..Default::default()
        };
        Ok(view)
    };
    Options::default().write(&mut out, false, vec![adapter("1-3")], read)?;
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("[1] Example \"Pad\" 1  [045e:0b00] · Connected · ~50% (charging) · event1")
    );
    assert!(text.contains("[1.2] Headset  [045e:0111] · Control ID 42.1.2"));
    assert!(text.contains("[2] Gamepad  [045e:0b00] · Connected · ~-51 dBm"));
    assert!(text.contains("[2.3] Accessory\n"));
    assert!(!text.contains("Firmware"));
    let mut out = Vec::new();
    parse("1")
        .unwrap()
        .write(&mut out, false, vec![adapter("1-3")], read)?;
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Signal       Unavailable"));
    assert!(text.contains("Linked for   32s") && text.contains("Last input   None yet"));
    assert!(text.contains("Profile      3"));
    assert!(text.lines().all(|line| line.chars().count() <= 80));
    Ok(())
}
