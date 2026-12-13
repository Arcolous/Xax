use std::process::Command;

#[test]
fn invalid_argument_bytes_report_a_usage_error() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let output = Command::new(env!("CARGO_BIN_EXE_xax"))
        .args(["rename", "1"])
        .arg(OsStr::from_bytes(b"Pad\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("UTF-8"));
}

#[test]
fn adapter_errors_show_only_the_requested_command_before_usb_lookup() {
    for args in [
        &["rename", "1"][..],
        &["rename", "17", "Blue"],
        &["rename", "1", "--port"],
        &["rename", "1", "--clera"],
        &["rename", "1", "--port", "1-2"],
        &["rename", "1", "Blue", "--port", ""],
        &["rename", "1", "Blue", "Pad"],
        &["identify"],
        &["identify", "17"],
        &["identify", "1", "extra"],
        &["test-rumble"],
        &["test-rumble", "invalid"],
        &["test-rumble", "1", "--port"],
        &["rumble"],
        &["rumble", "enable"],
        &["rumble", "off", "--port", "1-2"],
        &["rumble", "0", "off"],
        &["rumble", "1", "yes"],
        &["rumble", "invalid", "on"],
        &["rumble", "1", "off", "--port"],
        &["unpair"],
        &["paired", "1"],
        &["approve"],
        &["approve", "1"],
        &["approve", "fffffffffffffffg"],
        &["deny", "010101010101"],
        &["deny", "0101010101010101", "--port"],
        &["chatpad", "on"],
        &["chatpad", "17", "off"],
        &["chatpad", "2", "allow"],
        &["pair", "--stop", "--port"],
        &["pair", "--wait", "--stop"],
        &["pair", "--wait", "--port"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_xax"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            error.starts_with(&format!("Usage: xax {} ", args[0])),
            "{error}"
        );
        assert!(error.lines().all(|line| line.len() <= 80));
        if args[0] == "rename" {
            assert!(error.contains("xax rename SLOT|DEVICE_ID --clear"));
            assert!(error.contains(r#"xax rename 1 "Living Room""#));
            assert!(!error.contains("unpair"));
        }
    }
}

#[test]
fn help_is_never_saved_as_a_nickname() {
    for args in [["rename", "1", "--help"], ["rename", "1", "-h"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_xax"))
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(output.stdout.starts_with(b"Usage: xax rename "));
    }
}

#[test]
fn status_shows_help_and_validates_slot_filters() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xax"))
            .args(args)
            .output()
            .unwrap()
    };
    let help = run(&["status", "--help"]);
    assert!(help.status.success());
    assert!(help.stdout.starts_with(b"Usage: xax status [SLOT]"));
    for args in [
        &["status", "0"][..],
        &["status", "17"],
        &["status", "1", "2"],
        &["status", "1", "--port"],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stderr, help.stdout);
    }
    let out = run(&["status", "--port", "absent-usb-port", "16", "--json"]);
    assert!(out.status.success());
    assert_eq!(out.stdout, b"{\"adapters\":[]}\n");
}

#[test]
fn wireless_commands_are_available_in_the_standard_build() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xax"))
            .args(args)
            .output()
            .unwrap()
    };
    let help = run(&["--help"]);
    let wifi = run(&["wifi", "--help"]);
    assert_eq!(run(&[]).stdout, help.stdout);
    for command in [
        "xax pair --wait",
        "xax status --watch",
        "xax wifi",
        "xax approve REQUEST",
        "xax deny REQUEST",
        "xax chatpad SLOT|DEVICE_ID on|off",
    ] {
        assert!(String::from_utf8_lossy(&help.stdout).contains(command));
    }
    assert!(wifi.status.success());
    assert!(String::from_utf8_lossy(&wifi.stdout).contains("--share"));
    assert!(String::from_utf8_lossy(&wifi.stdout).contains("--saved"));
    assert!(String::from_utf8_lossy(&wifi.stdout).contains("--pause-nm"));
    assert!(String::from_utf8_lossy(&wifi.stdout).contains("--wifi-only"));
    for field in [
        "wifi on",
        "wifi off",
        "across",
        "Dongles take priority",
        "unblocked",
        "30 seconds",
    ] {
        assert!(String::from_utf8_lossy(&wifi.stdout).contains(field));
    }
    for args in [
        &["wifi", "on", "--share"][..],
        &["wifi", "on", "../wlan0"],
        &["wifi", "on", "wlan0", "--share"],
        &["wifi", "off", "all"],
        &["wifi", "status", "--now"],
        &["wifi", "run", "../lo"][..],
        &["wifi", "probe", "wlan0", "--channel", "52"],
        &["wifi", "run", "wlan0", "--share", "--channel", "36"],
        &["wifi", "run", "wlan0", "--channel", "1", "--share"],
        &["wifi", "run", "wlan0", "--share", "--pause-nm"],
        &["wifi", "run", "wlan0", "--pause-nm", "--share", "--saved"],
        &["wifi", "probe", "wlan0", "--wifi-only"],
        &["wifi", "run", "wlan0", "--wifi-only", "--wifi-only"],
        &["wifi", "probe", "wlan0", "--pause-nm"],
        &["wifi", "test-radio", "wlan0", "--pause-nm"],
        &["wifi", "run", "wlan0", "--pause-nm", "--pause-nm"],
        &["wifi", "run", "wlan0", "--pair", "--saved"],
        &["wifi", "run", "wlan0", "--saved", "--pair"],
        &["wifi", "probe", "wlan0", "--saved"],
        &["wifi", "test-radio", "wlan0", "--saved"],
        &["wifi", "run", "--share"],
        &["wifi", "test-radio", "lo", "--takeover"],
    ] {
        assert_eq!(run(args).status.code(), Some(2), "{args:?}");
    }
    let output = run(&["wifi", "probe", "lo"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no Wi-Fi radio"));
    let idle = run(&[
        "wifi",
        "run",
        "lo",
        "--channel",
        "36",
        "--pause-nm",
        "--saved",
    ]);
    assert!(String::from_utf8_lossy(&idle.stderr).contains("no Wi-Fi radio"));
}

#[test]
fn usb_firmware_and_takeover_require_explicit_local_configuration() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xax"))
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["run", "--takeover"][..],
        &["run", "1-1", "--takeover"],
        &["run", "--wifi-only"],
        &["run", "--usb-firmware"],
        &["run", "--usb-firmware", "--takeover"],
        &["test-triggers", "1-1", "--takeover"],
    ] {
        assert_eq!(run(args).status.code(), Some(2), "{args:?}");
    }
    for file in [
        "https://example.invalid/xbox.bin",
        "/dev/null",
        "Cargo.toml",
    ] {
        let out = run(&["run", "--usb-firmware", file, "--takeover"]);
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty(), "must validate before watching USB");
    }
}
