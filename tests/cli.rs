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
