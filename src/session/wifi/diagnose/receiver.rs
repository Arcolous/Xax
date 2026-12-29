// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Only USB discovery may select a receiver. Never infer one from a driver
//! name or let an offline fixture select a live device.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::session::wifi) enum Driver {
    Mt76x2u,
    Xone,
    Other,
    Unbound,
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::session::wifi) struct Receiver {
    pub product: u16,
    driver: Driver,
    revision: Option<u16>,
    speed_mbps: Option<u32>,
    autosuspend: Option<bool>,
    suspended: Option<bool>,
    station_errno: Option<i32>,
    blocked: bool,
    station: bool,
    // Only project counters and radio state from a running driver. The
    // full status document can contain names, paths and approval requests.
    direct_usb: Option<bool>,
    channel: Option<u8>,
    connected: Option<usize>,
    pairing: Option<bool>,
    errors: Option<usb::Stats>,
}

impl Receiver {
    pub fn inspect(
        adapter: &usb::Adapter,
        station: &io::Result<(String, u32)>,
        live: Option<&status::Snapshot>,
    ) -> Self {
        let read = |field: &str| {
            std::fs::read_to_string(adapter.sysfs().join(field))
                .ok()
                .map(|v| v.trim().to_owned())
        };
        Self {
            revision: read("bcdDevice").and_then(|v| u16::from_str_radix(&v, 16).ok()),
            speed_mbps: read("speed").and_then(|v| v.parse().ok()),
            autosuspend: match read("power/control").as_deref() {
                Some("auto") => Some(true),
                Some("on") => Some(false),
                _ => None,
            },
            suspended: match read("power/runtime_status").as_deref() {
                Some("suspended") => Some(true),
                Some("active") => Some(false),
                _ => None,
            },
            station_errno: station.as_ref().err().and_then(io::Error::raw_os_error),
            product: u16::from_str_radix(&adapter.pid, 16).unwrap_or_default(),
            driver: match adapter.driver.as_deref() {
                Some("mt76x2u") => Driver::Mt76x2u,
                Some("xone-dongle" | "xone_dongle") => Driver::Xone,
                Some(_) => Driver::Other,
                None => Driver::Unbound,
            },
            blocked: station
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::NetworkDown),
            station: station.is_ok(),
            direct_usb: live
                .and_then(|s| s.transport)
                .map(|t| t == status::Transport::DirectUsb),
            channel: live.and_then(|s| s.channel),
            connected: live.map(|s| s.connected),
            pairing: live.map(|s| s.pairing),
            errors: live.and_then(|s| s.usb),
        }
    }

    pub fn show(&self) {
        println!(
            "  Xbox receiver 045e:{:04x}  |  Driver {:?}",
            self.product, self.driver
        );
        if let Some(speed) = self.speed_mbps {
            println!("  USB link {speed} Mb/s");
        }
        if self.suspended == Some(true) {
            println!("  The receiver was suspended during discovery.");
        }
        if let Some(direct) = self.direct_usb {
            let transport = if direct { "direct USB" } else { "Linux Wi-Fi" };
            println!(
                "  Xax is running over {transport}, {} connected, pairing {}",
                self.connected.unwrap_or_default(),
                self.pairing.unwrap_or_default()
            );
        }
        if let Some(channel) = self.channel {
            println!("  Active channel {channel}");
        }
        if let Some(s) = self.errors {
            println!(
                "  USB errors  WLAN {}  command {}  write {}  control {}  resets {}",
                s.wlan_read_errors,
                s.command_read_errors,
                s.write_errors,
                s.control_errors,
                s.resets
            );
        }
        if self.direct_usb == Some(true) {
            println!(
                "  Direct USB is already running. Use --capture for session timings and USB counters. A separate Wi-Fi card can add wireless headers."
            );
        } else if self.blocked {
            println!("  Receiver blocked. Check rfkill and the hardware switch.");
        } else if !self.station {
            println!(
                "  No usable mt76x2u station. Check driver binding, firmware and kernel probe messages. Xax left the USB driver alone."
            );
        }
    }
}

// Recheck the device node as well as the port. A replug can reuse the
// port and station name even when the new receiver is a different model.
pub(super) fn validate(adapter: &usb::Adapter, name: &str, parent: u32) -> io::Result<()> {
    // station() also checks the original device node, driver and PID.
    let (station, index) = adapter.station()?;
    if name != station || parent != index {
        return Err(station_changed());
    }
    Ok(())
}

pub(super) fn unit(adapter: &usb::Adapter) -> io::Result<String> {
    let path = adapter.sysfs().canonicalize()?;
    toggle::escape(&[
        "--path",
        "--template=xax@.service",
        path.to_str().ok_or_else(station_changed)?,
    ])
}
