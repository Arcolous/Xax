// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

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
            "accessory_keep_awake": slot == 1,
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
fn approval_instructions_include_the_right_port_and_permission() -> io::Result<()> {
    let mut view = snapshot();
    let device = &mut view.devices[0];
    device.state = State::AwaitingApproval;
    device.issuer = Some(crate::trust::Issuer::Unknown);
    device.chatpad_enabled = Some(false);
    device.approval = Some(Approval {
        kind: Permission::Device,
        request: "0123456789abcdef".into(),
    });
    let json = serde_json::to_value(&view)?;
    assert_eq!(json["devices"][0]["approval"]["kind"], "device");
    assert_eq!(json["devices"][0]["issuer"], "unknown");
    assert_eq!(json["devices"][0]["chatpad_enabled"], false);
    let render = |view: &Snapshot| -> io::Result<String> {
        let mut out = vec![];
        Options::default().write(&mut out, false, vec![adapter("1-3")], |_| {
            Ok(serde_json::from_value(serde_json::to_value(view)?)?)
        })?;
        Ok(String::from_utf8(out).unwrap())
    };
    let text = render(&view)?;
    for field in [
        "Uncertified device",
        "started pairing",
        "xax approve 0123456789abcdef --port 1-3",
        "xax deny 0123456789abcdef --port 1-3",
    ] {
        assert!(text.contains(field), "{text}");
    }
    view.devices[0].state = State::Connected;
    view.devices[0].approval.as_mut().unwrap().kind = Permission::Chatpad;
    let text = render(&view)?;
    assert!(text.contains("Uncertified device · Chatpad off"));
    assert!(text.contains("keyboard shortcuts"));
    Ok(())
}

#[test]
fn reads_snapshots_from_drivers_before_rumble_settings() {
    let mut old = serde_json::to_value(snapshot()).unwrap();
    old.as_object_mut().unwrap().remove("global_rumble");
    for device in old["devices"].as_array_mut().unwrap() {
        let fields = device.as_object_mut().unwrap();
        fields.remove("rumble_enabled");
        fields.remove("accessory_keep_awake");
    }
    let view: Snapshot = serde_json::from_value(old).unwrap();
    assert!(view.global_rumble && view.devices.iter().all(|d| d.rumble_enabled));
    assert!(
        view.devices
            .iter()
            .all(|d| d.accessory_keep_awake.is_none())
    );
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
        "Keep awake   off during accessory use",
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
    assert_eq!(d["accessory_keep_awake"], false);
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
fn status_reports_the_running_build_and_only_known_mismatches() -> io::Result<()> {
    let other_commit = format!("{} (abcdef012345)", env!("CARGO_PKG_VERSION"));
    for (version, mismatch) in [
        (None, false),
        (Some(crate::VERSION), false),
        (Some(env!("CARGO_PKG_VERSION")), false),
        (Some("0.0.1"), true),
        (Some(other_commit.as_str()), crate::VERSION.contains(' ')),
    ] {
        let read = |_: &str| {
            Ok(Snapshot {
                driver_version: version.map(str::to_owned),
                ..Default::default()
            })
        };
        let mut out = Vec::new();
        let mut options = parse("1").unwrap();
        options.write(&mut out, false, vec![adapter("1-1")], read)?;
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.contains("Version mismatch"), mismatch);
        if let Some(version) = version {
            assert!(text.contains(version));
        }
        let mut out = Vec::new();
        options.json = true;
        options.write(&mut out, false, vec![adapter("1-1")], read)?;
        let report: Value = serde_json::from_slice(&out)?;
        let adapter = &report["adapters"][0];
        assert_eq!(adapter["driver_version"].as_str(), version);
        assert_eq!(adapter["version_mismatch"] == true, mismatch);
    }
    Ok(())
}

#[test]
fn diagnostics_require_idle_controllers_and_no_pending_pairing() {
    use PairingFeedback::*;
    let mut view = snapshot();
    view.pairing = false;
    view.pairing_seconds = 0;
    view.connected = 0;
    assert!(view.busy_for_diagnostics(), "device still associating");
    view.devices.clear();

    for feedback in [Verifying, AwaitingApproval] {
        view.pairing_feedback = Some(feedback);
        assert!(view.busy_for_diagnostics());
    }
    view.pairing_feedback = None;
    view.pairing_restart_seconds = Some(12);
    assert!(view.busy_for_diagnostics());
    view.pairing_restart_seconds = None;
    view.pairing_resync_seconds = Some(8);
    assert!(view.busy_for_diagnostics());
    view.pairing_resync_seconds = None;

    // A completed result can stay visible after the controller leaves.
    for feedback in [
        Paired {
            slot: 1,
            name: "Gamepad".into(),
        },
        Denied,
        TimedOut,
        Cancelled,
        Failed,
    ] {
        view.pairing_feedback = Some(feedback);
        assert!(!view.busy_for_diagnostics());
    }
}

#[test]
fn pairing_station_prompt_keeps_admission_closed_and_explains_the_retry() -> io::Result<()> {
    let mut view = snapshot();
    assert!(
        serde_json::to_value(&view)?
            .get("pairing_restart_seconds")
            .is_none()
    );
    view.pairing = false;
    view.pairing_seconds = 0;
    view.pairing_feedback = Some(PairingFeedback::Verifying);
    view.pairing_restart_seconds = Some(27);
    let data = serde_json::to_value(&view)?;
    assert_eq!(data["pairing_restart_seconds"], 27);
    assert_eq!(data["pairing_feedback"]["state"], "verifying");
    let mut out = Vec::new();
    Options::default().write(&mut out, false, vec![adapter("1-3")], |_| {
        Ok(serde_json::from_value(data.clone())?)
    })?;
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Pairing window closed"));
    assert!(text.contains("hold sync again") && text.contains("27s left"));
    assert!(!text.contains("Verifying device"));
    assert!(data.get("pairing_resync_seconds").is_none());
    view.pairing_restart_seconds = None;
    view.pairing_resync_seconds = Some(13);
    let data = serde_json::to_value(&view)?;
    assert!(data.get("pairing_restart_seconds").is_none());
    assert_eq!(data["pairing_resync_seconds"], 13);
    let mut out = Vec::new();
    Options::default().write(&mut out, false, vec![adapter("1-3")], |_| {
        Ok(serde_json::from_value(data.clone())?)
    })?;
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Hold sync again on the same controller"));
    assert!(text.contains("13s left"));
    assert!(!text.contains("off and back on") && !text.contains("Verifying device"));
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
fn headset_diagnostics_distinguish_missing_volume_from_a_stall() -> io::Result<()> {
    for missing in [true, false] {
        let mut out = Vec::new();
        parse("1")
            .unwrap()
            .write(&mut out, false, vec![adapter("1-3")], |_| {
                let mut view = snapshot();
                let audio = view.devices[0].accessories[0].audio.as_mut().unwrap();
                assert!(!audio.missing_volume && !audio.microphone_stalled);
                audio.missing_volume = missing;
                audio.microphone_stalled = !missing;
                audio.microphone = missing;
                Ok(view)
            })?;
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.contains("read-only defaults"), missing);
        assert_eq!(text.contains("Microphone 100%"), missing);
        assert_eq!(text.contains("no valid capture for 10 seconds"), !missing);
        assert!(text.lines().all(|line| line.chars().count() <= 80));
    }
    Ok(())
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

fn diagnostic_snapshot() -> Snapshot {
    let mut view = snapshot();
    view.channel = Some(36);
    view.channel_optimization = Some(ChannelOptimization {
        last_change: Some(ChannelChange {
            ms_ago: 12_000,
            from_channel: 44,
            to_channel: 36,
            reason: ChannelReason::RepeatedLoss,
        }),
    });
    view.transport = Some(Transport::DirectUsb);
    view.usb = Some(usb::Stats {
        wlan_read_errors: 2,
        ..Default::default()
    });
    let loss = |slot| Disconnect {
        slot,
        channel: Some(44),
        ms_ago: 12000,
        reason: "adapter reported link loss".into(),
        signal_dbm: Some(-84),
        signal_age_ms: Some(40),
        packet_age_ms: Some(30),
        report_age_ms: Some(50),
        wifi_polling: None,
    };
    let sample = HealthSample {
        ms_ago: 1234,
        window_ms: 5000,
        channel: 44,
        signal_dbm: Some(-64),
        report_hz: 105.2,
        max_report_interval_us: Some(18300),
        max_driver_delay_us: Some(135),
        wake_hz: None,
        max_wake_interval_us: None,
    };
    view.devices[1].wireless = Some(Wireless {
        packets: 100,
        last_packet_ms_ago: Some(4),
        input_reports: 80,
        input_size_mismatch: Some(InputSizeMismatch {
            count: 4,
            received: 45,
            advertised: 44,
        }),
        last_report_ms_ago: Some(10),
        report_interval_us: Some(8125),
        max_report_interval_us: Some(20450),
        dropped_audio_periods: None,
        audio_delivery: None,
        wifi_polling: None,
        driver_delay: Some(DriverDelay {
            samples: 80,
            p50_us: 12,
            p95_us: 47,
            max_us: 135,
        }),
        signal_history: vec![
            SignalSample {
                ms_ago: 1100,
                dbm: -65,
            },
            SignalSample {
                ms_ago: 15,
                dbm: -51,
            },
        ],
        history: History {
            reconnects: 1,
            last_reconnect: Some(Recovery {
                association_ms: 3600,
                ready_ms: 9900,
                input_gap_ms: Some(10200),
            }),
            recent_disconnects: vec![loss(2), loss(4)],
            health_history: vec![sample],
        },
    });
    view.offline.push(Offline {
        slot: 3,
        history: History {
            reconnects: 0,
            last_reconnect: None,
            recent_disconnects: vec![loss(3)],
            health_history: vec![sample],
        },
    });
    // Exercise the actual serialized driver-to-CLI boundary.
    serde_json::from_slice(&serde_json::to_vec(&view).unwrap()).unwrap()
}

#[test]
fn diagnostics_are_scoped_and_work_while_a_slot_is_empty() -> io::Result<()> {
    let render = |args: &str| -> io::Result<String> {
        let opts = parse(args).unwrap();
        let mut out = Vec::new();
        opts.write(
            &mut out,
            false,
            vec![adapter("1-1"), adapter("1-2")],
            |port| {
                assert_eq!(port, "1-2");
                Ok(diagnostic_snapshot())
            },
        )?;
        Ok(String::from_utf8(out).unwrap())
    };
    let text = render("2 --port 1-2 --watch")?;
    for field in [
        "Channel 36",
        "Automatic channel optimization enabled",
        "44 → 36 · 12.000 s ago · repeated link loss",
        "USB errors   WLAN 2",
        "Signal       ~-51 dBm · 15 ms ago",
        "-65 -51",
        "Last packet  4 ms ago",
        "Last report  10 ms ago",
        "Wrong size   4 reports rejected · last 45 bytes · advertised 44 bytes",
        "8.125 ms latest · 20.450 ms longest",
        "Driver delay 12 µs p50 · 47 µs p95 · 135 µs max (n=80)",
        "Health history",
        "1.234 s",
        "105.2",
        "18.30",
        "Reconnects   1",
        "Associated in 3.600 s · ready in 9.900 s",
        "10.200 s across reconnect",
        "ch 44 · slot 4 · adapter reported link loss",
        "Packet age 30 ms · report age 50 ms",
    ] {
        assert!(text.contains(field), "{field} in {text}");
    }
    assert!(!text.contains("slot 3") && !text.contains("event1"));
    assert!(text.lines().all(|s| s.chars().count() <= 80), "{text}");
    assert_eq!(render("2 --port 1-2")?, text);
    let overview = render("--port 1-2")?;
    assert!(overview.contains("~-51 dBm"));
    for detail in [
        "Automatic channel optimization",
        "USB errors",
        "RSSI (dBm)",
        "Last report",
        "Driver delay",
        "Health history",
        "Last drop",
        "Earlier",
    ] {
        assert!(!overview.contains(detail), "{detail} in {overview}");
    }
    let empty = render("3 --port 1-2")?;
    assert!(
        empty.contains("Slot 3 is empty.") && empty.contains("slot 3 · adapter reported link loss")
    );
    assert!(!empty.contains("Last report"));
    assert!(empty.contains("Health history") && empty.contains("105.2"));
    let json: Value = serde_json::from_str(&render("--port 1-2 2 --json")?)?;
    let a = &json["adapters"][0];
    assert_eq!(a["connected"], 2);
    assert_eq!(
        a["channel_optimization"]["last_change"]["reason"],
        "repeated_loss"
    );
    assert_eq!(a["usb"]["wlan_read_errors"], 2);
    assert_eq!(a["devices"][0]["wireless"]["driver_delay"]["p95_us"], 47);
    assert_eq!(
        a["devices"][0]["wireless"]["health_history"][0]["channel"],
        44
    );
    assert!(a.get("offline").is_none());
    assert_eq!(
        a["devices"][0]["wireless"]["last_reconnect"]["input_gap_ms"],
        10200
    );
    let offline: Value = serde_json::from_str(&render("--port 1-2 3 --json")?)?;
    assert_eq!(offline["adapters"][0]["offline"][0]["slot"], 3);
    assert_eq!(
        offline["adapters"][0]["offline"][0]["health_history"][0]["signal_dbm"],
        -64
    );
    assert_eq!(offline["adapters"][0]["devices"], json!([]));
    Ok(())
}

#[test]
fn older_snapshots_do_not_invent_measurements() -> io::Result<()> {
    let mut out = Vec::new();
    let opts = parse("2").unwrap();
    opts.write(&mut out, false, vec![adapter("1-2")], |_| Ok(snapshot()))?;
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("Wireless diagnostics unavailable") && text.contains("~-51 dBm"));
    assert!(!text.contains("USB errors") && !text.contains("Reconnects"));
    Ok(())
}

fn full_radio() -> Snapshot {
    let mut view = serde_json::to_value(diagnostic_snapshot()).unwrap();
    view["driver_version"] = json!(crate::VERSION);
    view["offline"] = json!([]);
    view["transport"] = json!("wifi");
    view["usb"] = Value::Null;
    view["connected"] = json!(crate::session::MAX_SLOTS);
    let mut device = view["devices"][1].take();
    device["nickname"] = json!("🎮".repeat(16));
    device["name"] = json!("Xbox Elite Wireless Controller Series 2");
    device["control_id"] = json!("1234567.16.0");
    let mut acc = device["accessories"][0].take();
    acc["battery"] = device["battery"].clone();
    // Third-party models may have long names in the local hardware database.
    acc["name"] = json!("A".repeat(78));
    acc["control_id"] = json!("1234567.16.7");
    acc["firmware"] = json!("5.23.1001.2345");
    acc["capabilities"] = device["capabilities"].clone();
    acc["event_path"] = json!("/dev/input/event123");
    device["accessories"] = Value::Array(vec![acc; 7]);
    let wireless = &mut device["wireless"];
    wireless["packets"] = json!(12_345_678);
    wireless["input_reports"] = json!(7_654_321);
    wireless["dropped_audio_periods"] = json!(12_345_678);
    wireless["audio_delivery"] = json!({
        "submitted": 123_456_789, "with_rumble": 12_345_678,
        "superseded": 10_000_000, "expired": 1_234_567,
        "queue_full": 1_111_110, "oversized": 1
    });
    let sample = wireless["signal_history"][0].take();
    let mut loss = wireless["recent_disconnects"][0].take();
    loss["reason"] = json!("Wi-Fi controller stopped responding");
    loss["ms_ago"] = json!(12_345_678);
    loss["report_age_ms"] = json!(123_456);
    loss["signal_age_ms"] = json!(2000);
    loss["packet_age_ms"] = json!(2000);
    let polling = json!({
        "window_ms": 10000, "wake_hz": 124.8, "report_hz": 125.1, "intervals": 256,
        "p50_us": 8000, "p95_us": 8200, "max_us": 16100
    });
    loss["wifi_polling"] = polling.clone();
    wireless["wifi_polling"] = polling;
    let mut health = wireless["health_history"][0].take();
    health["ms_ago"] = json!(12_345_678);
    health["wake_hz"] = json!(123.4);
    health["max_wake_interval_us"] = json!(18420);
    wireless["health_history"] = Value::Array(vec![health; HEALTH_SAMPLES]);
    wireless["signal_history"] = Value::Array(vec![sample; 8]);
    wireless["recent_disconnects"] = Value::Array(vec![loss; 6]);
    view["devices"] = Value::Array(vec![device; crate::session::MAX_SLOTS as usize]);
    let mut snapshot: Snapshot = serde_json::from_value(view).unwrap();
    for (i, device) in snapshot.devices.iter_mut().enumerate() {
        device.slot = (i + 1) as u8;
        for (j, accessory) in device.accessories.iter_mut().enumerate() {
            accessory.index = (j + 1) as u8;
        }
    }
    snapshot
}

#[test]
fn full_radio_with_history_fits_one_status_reply() {
    let bytes = serde_json::to_vec(&full_radio()).unwrap();
    assert!(bytes.len() <= socket::LIMIT, "{} bytes", bytes.len());
}

#[test]
#[ignore = "requires Linux abstract Unix sockets"]
fn linux_status_delivers_a_full_radio_with_history() -> io::Result<()> {
    let port = format!("full-{}", std::process::id());
    let mut server = Server::bind(&port)?;
    let snapshot = full_radio();
    let expected = serde_json::to_value(&snapshot)?;
    let reply = thread::scope(|scope| {
        let reader = scope.spawn(|| read(&port));
        let mut pending = Some(snapshot);
        while pending.is_some() && !reader.is_finished() {
            server.poll(Instant::now(), || pending.take().unwrap());
            thread::sleep(Duration::from_millis(1));
        }
        reader.join().unwrap()
    })?;
    assert_eq!(serde_json::to_value(reply)?, expected);
    Ok(())
}

#[test]
fn watch_follows_automatic_wifi_and_dongles_without_changing_explicit_ports() -> io::Result<()> {
    let watch = parse("--watch --json 2").unwrap();
    for usb in [false, true, false] {
        let (current, adapters) = watch.refresh(
            || Ok(if usb { vec![adapter("1-2")] } else { vec![] }),
            |adapters| Ok(adapters.is_empty().then(|| "wifi:wl0".to_owned())),
        )?;
        let mut out = Vec::new();
        current.write(&mut out, false, adapters, |_| Ok(snapshot()))?;
        let report: Value = serde_json::from_slice(&out)?;
        let seen = &report["adapters"][0];
        assert_eq!(seen["port"], if usb { "1-2" } else { "wifi:wl0" });
        assert_eq!(seen["devices"][0]["slot"], 2);
    }
    let fixed = parse("--port wifi:wl1").unwrap();
    let (current, adapters) = fixed.refresh(|| panic!("USB scan"), |_| panic!("override"))?;
    assert_eq!(current.port, fixed.port);
    assert!(adapters.is_empty());
    parse("--port 1-3")
        .unwrap()
        .refresh(|| Ok(vec![]), |_| panic!("override"))?;
    Ok(())
}

#[test]
fn playback_status_distinguishes_clean_delivery_from_an_unused_headset() -> io::Result<()> {
    let show = |delivery| -> io::Result<String> {
        let mut out = Vec::new();
        parse("2 --port wifi:wlp96s0")
            .unwrap()
            .write(&mut out, false, vec![], |_| {
                let mut view = diagnostic_snapshot();
                view.transport = Some(Transport::Wifi);
                view.usb = None;
                let w = view.devices[1].wireless.as_mut().unwrap();
                w.dropped_audio_periods = Some(0);
                w.audio_delivery = delivery;
                Ok(view)
            })?;
        Ok(String::from_utf8(out).unwrap())
    };
    assert!(!show(None)?.contains("Dropped playback periods"));
    let text = show(Some(AudioDelivery {
        submitted: 499,
        with_rumble: 123,
        stereo_acked: 440,
        stereo_unacked: 2,
        stereo_assisted: 17,
        ..Default::default()
    }))?;
    assert!(text.contains("Dropped playback periods · 0 · 499 submitted · 123 with rumble"));
    assert!(text.contains("440 acknowledged · 2 unacknowledged · 17 sent between wakes"));
    assert!(!text.contains("superseded"));
    Ok(())
}

#[test]
fn native_wifi_is_explicit_and_keeps_usb_status_separate() -> io::Result<()> {
    let usb = serde_json::to_value(diagnostic_snapshot())?;
    assert_eq!(usb["transport"], "direct_usb");
    assert!(usb.get("passive_channel").is_none());
    assert!(usb["devices"][1]["wireless"].get("wifi_polling").is_none());
    for json in [true, false] {
        let mut options = parse("2 --port wifi:wlp96s0").unwrap();
        options.json = json;
        let mut out = Vec::new();
        options.write(&mut out, false, vec![adapter("1-2")], |port| {
            assert_eq!(port, "wifi:wlp96s0");
            let mut view = diagnostic_snapshot();
            view.usb = None;
            view.transport = Some(Transport::Wifi);
            view.channel_optimization = None;
            view.passive_channel = Some(PassiveChannel {
                quality: Some(ChannelQuality::Degraded),
                windows: 9,
                stalled_windows: 3,
                link_losses: 2,
            });
            let wireless = view.devices[1].wireless.as_mut().unwrap();
            wireless.dropped_audio_periods = Some(17);
            wireless.audio_delivery = Some(AudioDelivery {
                submitted: 125,
                with_rumble: 42,
                superseded: 12,
                expired: 5,
                ..Default::default()
            });
            wireless.history.health_history[0].wake_hz = Some(121.5);
            wireless.history.health_history[0].max_wake_interval_us = Some(56000);
            wireless.wifi_polling = Some(WifiPolling {
                window_ms: 10_000,
                wake_hz: 124.8,
                report_hz: 123.,
                intervals: 256,
                p50_us: 8000,
                p95_us: 8200,
                max_us: 16100,
            });
            wireless.history.recent_disconnects[0].wifi_polling = Some(WifiPolling {
                report_hz: 56.,
                ..wireless.wifi_polling.unwrap()
            });
            Ok(view)
        })?;
        if json {
            let view: Value = serde_json::from_slice(&out)?;
            let adapters = view["adapters"].as_array().unwrap();
            assert_eq!(adapters.len(), 1);
            assert_eq!(adapters[0]["transport"], "wifi");
            assert!(adapters[0]["usb"].is_null());
            assert!(adapters[0]["product_id"].is_null());
            assert!(adapters[0].get("channel_optimization").is_none());
            assert_eq!(adapters[0]["passive_channel"]["quality"], "degraded");
            assert_eq!(adapters[0]["passive_channel"]["stalled_windows"], 3);
            assert_eq!(adapters[0]["devices"][0]["slot"], 2);
            let rate = &adapters[0]["devices"][0]["wireless"]["wifi_polling"];
            assert_eq!(
                adapters[0]["devices"][0]["wireless"]["dropped_audio_periods"],
                17
            );
            assert_eq!(
                adapters[0]["devices"][0]["wireless"]["audio_delivery"]["with_rumble"],
                42
            );
            assert_eq!(rate["wake_hz"], 124.8);
            assert_eq!(rate["report_hz"], 123.);
            let previous = &adapters[0]["devices"][0]["wireless"]["recent_disconnects"][0];
            assert_eq!(previous["wifi_polling"]["report_hz"], 56.);
        } else {
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("Xbox Wireless over Wi-Fi"));
            assert!(
                text.contains("Dropped playback periods · 17 · 125 submitted · 42 with rumble")
            );
            assert!(text.contains("12 superseded · 5 expired"));
            assert!(
                text.contains("Wake Hz") && text.contains("121.5   56.00"),
                "{text}"
            );
            assert!(!text.contains("Automatic channel optimization"));
            assert!(
                text.contains("Passive channel optimization · degraded · shared channel fixed")
            );
            assert!(text.contains("Wake gaps in 3 of 9 windows · 2 link losses"));
            assert!(text.contains("124.8 Hz wake · 123.0 Hz input over 10.0 s"));
            assert!(text.contains("8.00 ms p50 · 8.20 ms p95 · 16.10 ms max (n=256)"));
            assert!(text.contains("Before loss · 124.8 Hz wake · 56.0 Hz input"));
            assert!(!text.contains("USB") && !text.contains("Update the running driver"));
        }
    }
    Ok(())
}

#[test]
fn wifi_waiting_state_is_not_an_online_empty_radio() -> io::Result<()> {
    let state = WifiState::Failed {
        reason: "Unsupported Wi-Fi channel".into(),
        retry: Retry::ChannelChange,
    };
    let mut options = parse("--port wifi:wlan0").unwrap();
    for json in [true, false] {
        options.json = json;
        let mut out = Vec::new();
        options.write(&mut out, false, vec![], |_| {
            Ok(Snapshot {
                driver_version: Some(crate::VERSION.to_owned()),
                wifi_service: Some(state.clone()),
                ..Default::default()
            })
        })?;
        if json {
            let report: serde_json::Value = serde_json::from_slice(&out)?;
            let radio = &report["adapters"][0];
            assert_eq!(radio["online"], false);
            assert_eq!(radio["driver_version"], crate::VERSION);
            assert_eq!(radio["wifi_service"]["retry"], "channel_change");
            assert_eq!(radio["wifi_service"]["reason"], "Unsupported Wi-Fi channel");
            assert!(radio.get("devices").is_none());
        } else {
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains(&state.to_string()));
            assert!(!text.contains("Online"));
        }
    }
    Ok(())
}

#[test]
fn wifi_status_includes_only_observed_queue_and_dispatch_peaks() -> io::Result<()> {
    for queue in [None, Some(50_000)] {
        let mut out = Vec::new();
        parse("1 --port wifi:wlan0")
            .unwrap()
            .write(&mut out, false, vec![], |_| {
                Ok(Snapshot {
                    input_timing: Some(InputTiming {
                        max_queue_us: queue,
                        max_work_us: 220,
                    }),
                    ..Default::default()
                })
            })?;
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("input loop work 220 µs"));
        assert_eq!(text.contains("monitor queue 50000 µs"), queue.is_some());
    }
    Ok(())
}
