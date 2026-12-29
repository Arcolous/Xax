// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use std::process::Command;

#[test]
fn version_uses_the_built_binary_without_a_checkout_or_services() {
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xax"))
            .current_dir("/")
            .env_clear()
            .env("PATH", "")
            .args(args)
            .output()
            .unwrap()
    };
    let version = env!("XAX_VERSION");
    assert_eq!(
        version.split_whitespace().next(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    for flag in ["--version", "-V"] {
        let output = run(&[flag]);
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, format!("xax {version}\n").as_bytes());
        assert_eq!(run(&[flag, "extra"]).status.code(), Some(2));
    }
}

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
        &["power-off"],
        &["power-off", "0"],
        &["power-off", "1", "extra"],
        &["keep-awake", "off"],
        &["keep-awake", "17", "off"],
        &["keep-awake", "1", "yes"],
        &["keep-awake", "invalid", "on"],
        &["keep-awake", "1", "off", "--port"],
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
fn tray_help_does_not_require_a_desktop_session() {
    let output = Command::new(env!("CARGO_BIN_EXE_xax"))
        .args(["tray", "--help"])
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(
        output
            .stdout
            .starts_with(b"Usage: xax tray [show|hide|status]")
    );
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
        "xax --version",
        "xax pair --wait",
        "xax status --watch",
        "xax tray show",
        "xax wifi",
        "xax approve REQUEST",
        "xax deny REQUEST",
        "xax chatpad SLOT|DEVICE_ID on|off",
        "xax keep-awake SLOT|DEVICE_ID on|off",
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
        "wifi mode",
        "Shared mode is the default",
        "--dedicated",
        "wifi test-wake",
        "wifi report",
        "wifi diagnose",
        "wifi replay",
        "--wake",
        "Off by default",
        "across",
        "Dongles take priority",
        "unblocked",
        "pauses scans",
        "--auto",
        "xax unpair",
        "6 GHz",
        "Prefer 5 GHz",
        "2.4 GHz connections",
        "temporary roam to 5 GHz",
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
        &["wifi", "probe", "wlan0", "--auto"],
        &["wifi", "diagnose", "../wlan0"],
        &["wifi", "diagnose", "wlan0", "wlan1"],
        &["wifi", "diagnose", "--report-only", "--report-only"],
        &["wifi", "diagnose", "--output"],
        &["wifi", "diagnose", "--port"],
        &["wifi", "diagnose", "--port", "../1-2"],
        &["wifi", "diagnose", "--port", "1-2", "wlan0"],
        &["wifi", "diagnose", "--channel", "1"],
        &["wifi", "diagnose", "wlan0", "--channel", "1"],
        &["wifi", "diagnose", "--port", "1-2", "--channel", "0"],
        &["wifi", "diagnose", "--port", "1-2", "--channel", "37"],
        &[
            "wifi",
            "diagnose",
            "--port",
            "1-2",
            "--channel",
            "1",
            "--channel",
            "36",
        ],
        &[
            "wifi",
            "diagnose",
            "--port",
            "1-2",
            "--channel",
            "1",
            "--report-only",
        ],
        &[
            "wifi",
            "diagnose",
            "--port",
            "1-2",
            "--channel",
            "1",
            "--observer",
            "wl1",
        ],
        &["wifi", "diagnose", "--capture", "--capture"],
        &["wifi", "diagnose", "--capture", "--report-only"],
        &["wifi", "diagnose", "--report-only", "--observer", "wlan1"],
        &["wifi", "diagnose", "--observer", "../wl0"],
        &["wifi", "diagnose", "--observer"],
        &["wifi", "diagnose", "--pair"],
        &["wifi", "diagnose", "--usb-firmware", "02fe.bin"],
        &["wifi", "diagnose", "--capture", "--takeover"],
        &["wifi", "replay", "somefile", "--compare"],
        &["wifi", "replay"],
        &["wifi", "replay", "log.jsonl", "extra"],
        &["wifi", "report", "../wlan0"],
        &["wifi", "report", "wlan0", "--share"],
        &["wifi", "report", "wlan0", "--pair"],
        &["wifi", "run", "wlan0", "--auto", "--saved"],
        &["wifi", "run", "wlan0", "--auto", "--auto"],
        &["wifi", "run", "wlan0", "--wake", "--wake"],
        &["wifi", "mode", "other"],
        &["wifi", "mode", "shared", "dedicated"],
        &["wifi", "run", "wlan0", "--share", "--dedicated"],
        &["wifi", "run", "wlan0", "--dedicated", "--share"],
        &["wifi", "probe", "wlan0", "--dedicated", "--dedicated"],
        &["wifi", "test-wake", "wlan0", "--pair"],
        &["wifi", "test-wake", "wlan0", "--share", "--pause-nm"],
        &["wifi", "test-wake", "wlan0", "--auto"],
        &["wifi", "test-wake", "wlan0", "--wake"],
        &["wifi", "test-wake", "../wlan0"],
        &["wifi", "probe", "wlan0", "--wake"],
        &["wifi", "test-radio", "wlan0", "--wake"],
        &["wifi", "run", "wlan0", "--auto", "--wifi-only"],
        &["wifi", "run", "wlan0", "--auto", "--channel", "36"],
        &["wifi", "run", "wlan0", "--auto", "--pair"],
        &["wifi", "run", "wlan0", "--auto", "--pause-nm"],
        &["test-triggers", "wifi:wlan0", "--takeover"],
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
    let output = run(&["run", "wifi:lo"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no Wi-Fi radio"));
    let output = run(&["wifi", "probe", "lo"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no Wi-Fi radio"));
    for options in [
        &["--wake"][..],
        &["--wake", "--auto"],
        &["--auto", "--wake"],
        &["--share", "--wake"],
        &["--auto", "--share", "--wake"],
        &["--auto", "--dedicated"],
        &["--dedicated", "--channel", "36"],
        &["--pause-nm", "--dedicated"],
        &["--saved", "--pause-nm", "--wake"],
    ] {
        let output = run(&[&["wifi", "run", "lo"][..], options].concat());
        assert!(String::from_utf8_lossy(&output.stderr).contains("no Wi-Fi radio"));
    }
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

#[test]
#[ignore = "requires Linux abstract Unix sockets"]
fn linux_status_wifi_cli_routes_controller_commands_to_the_selected_card() -> std::io::Result<()> {
    use nix::poll::{PollFd, PollFlags, poll};
    use std::{
        io::{self, Write},
        os::{
            fd::AsFd,
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixListener},
        },
        process::Stdio,
        time::Duration,
    };

    let port = format!("wifi:test{}", std::process::id());
    let addr = SocketAddr::from_abstract_name(format!("xax.adapter.{port}"))?;
    let server = UnixListener::bind_addr(&addr)?;
    for args in [
        &["pair"][..],
        &["pair", "--stop"],
        &["pair", "--wait"],
        &["paired"],
        &["unpair", "1"],
        &["unpair", "7e0203040506"],
        &["rename", "1", "Living Room"],
        &["rename", "1", "--clear"],
        &["identify", "1"],
        &["rumble", "off"],
        &["rumble", "1", "on"],
        &["keep-awake", "1", "off"],
        &["keep-awake", "7e0203040506", "on"],
        &["test-rumble", "1"],
        &["power-off", "1"],
        &["power-off", "7e0203040506"],
        &["test-triggers"],
        &["approve", "0123456789abcdef"],
        &["deny", "0123456789abcdef"],
        &["chatpad", "1", "off"],
    ] {
        let child = Command::new(env!("CARGO_BIN_EXE_xax"))
            .args(args)
            .args(["--port", &port])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut fds = [PollFd::new(server.as_fd(), PollFlags::POLLIN)];
        assert_eq!(poll(&mut fds, 2000_u16)?, 1, "{args:?}");
        let (mut peer, _) = server.accept()?;
        peer.set_read_timeout(Some(Duration::from_secs(2)))?;
        assert_eq!(io::read_to_string(&peer)?, args.join(" "));
        peer.write_all(b"OK accepted")?;
        drop(peer);
        let output = child.wait_with_output()?;
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert_eq!(output.stdout, b"accepted\n");
    }
    Ok(())
}

#[test]
fn wifi_diagnose_keeps_a_single_private_log_on_discovery_failure() -> std::io::Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = nix::unistd::mkdtemp("/tmp/xax-cli-diagnostic-XXXXXX")?;
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_xax"))
            .current_dir(&dir)
            .args(args)
            .output()
    };
    let help = run(&["wifi", "diagnose", "--help"])?;
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("wifi replay FILE"));
    for option in ["--port", "--channel", "--capture", "--observer"] {
        assert!(String::from_utf8_lossy(&help.stdout).contains(option));
    }
    let output = run(&["wifi", "diagnose", "xxnohardware"])?;
    assert!(!output.status.success());
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    let path = fs::read_dir(&dir)?.next().unwrap()?.path();
    let name = path.file_name().unwrap().to_str().unwrap();
    let opaque = name
        .strip_prefix("xax-diagnostic-")
        .unwrap()
        .strip_suffix(".jsonl")
        .unwrap();
    assert_eq!(opaque.len(), 16);
    assert!(opaque.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(String::from_utf8_lossy(&output.stdout).contains(name));
    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    let log = fs::read_to_string(&path)?;
    assert!(log.contains(&format!(r#""xax":"{}""#, env!("XAX_VERSION"))));
    for id in ["xxnohardware", "/sys/", "no Wi-Fi radio", "/tmp/"] {
        assert!(!log.contains(id));
    }
    assert!(log.contains("discovery") && log.contains("finished"));
    let replay = run(&["wifi", "replay", name])?;
    assert!(replay.status.success());
    assert!(String::from_utf8_lossy(&replay.stdout).contains("--verbose"));
    assert!(!replay.stdout.contains(&0x1b));
    assert!(!output.stdout.contains(&0x1b));
    assert!(String::from_utf8_lossy(&output.stdout).contains(">>> Attach this file"));
    let compared = run(&["wifi", "replay", name, "--compare", name])?;
    assert!(compared.status.success());
    assert!(String::from_utf8_lossy(&compared.stdout).contains("No common channel"));
    let detail = run(&["wifi", "replay", name, "--verbose"])?;
    assert!(detail.status.success());
    assert!(String::from_utf8_lossy(&detail.stdout).contains("Discovery"));
    // A pager may quit before the first line. Close the reader before
    // spawning so the check does not depend on scheduling or pipe capacity.
    use std::os::unix::process::ExitStatusExt;
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    let closed = Command::new(env!("CARGO_BIN_EXE_xax"))
        .current_dir(&dir)
        .args(["wifi", "replay", name, "--verbose"])
        .stdout(writer)
        .output()?;
    assert!(closed.status.success() || closed.status.signal() == Some(nix::libc::SIGPIPE));
    assert!(closed.stderr.is_empty());
    assert!(
        !run(&["wifi", "diagnose", "--report-only", "lo", "--output", name])?
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&path)?, log);
    for (flag, out) in [("--capture", "usb"), ("--observer", "observer")] {
        let mut args = vec![
            "wifi",
            "diagnose",
            "--port",
            "99999-88.3",
            "--output",
            out,
            flag,
        ];
        if flag == "--observer" {
            args.push("noobserver");
        } else {
            args.extend(["--channel", "1"]);
        }
        let attempt = run(&args)?;
        assert!(!attempt.status.success());
        assert!(String::from_utf8_lossy(&attempt.stdout).contains("read-only"));
        assert!(!dir.join(out).with_added_extension("pcap").exists());
        assert!(!dir.join(out).with_added_extension("pcapng").exists());
        assert!(!fs::read_to_string(dir.join(out))?.contains("99999"));
        assert!(run(&["wifi", "replay", out])?.status.success());
    }
    fs::remove_dir_all(dir)
}
