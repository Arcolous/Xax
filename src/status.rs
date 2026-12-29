// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Read-only snapshots. Only these public fields cross the session boundary.
mod diagnostics;
mod timing;
pub use timing::*;
mod display;
pub use diagnostics::*;
mod socket;
#[cfg(test)]
mod tests;
use crate::usb;
use serde::{Deserialize, Serialize};
pub use socket::{Server, read};
use std::{
    io::{self, IsTerminal, Write},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub struct Battery {
    pub percent: u8,
    pub estimated: bool,
    pub rechargeable: bool,
    pub charging: Option<bool>,
    pub charge_error: bool,
}
#[derive(Serialize, Deserialize)]
pub struct Audio {
    pub microphone: bool,
    pub playback: bool,
    #[serde(default)]
    pub missing_volume: bool,
    #[serde(default)]
    pub microphone_stalled: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaddleInput {
    Pending,
    Acknowledged,
    Unconfirmed,
    Observed,
}

#[derive(Serialize, Deserialize)]
pub struct Capabilities {
    pub rumble: bool,
    pub paddles: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paddle_input: Option<PaddleInput>,
    pub share: bool,
    pub wheel_force: bool,
    pub flight_leds: bool,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Endpoint {
    pub index: u8,
    pub name: String,
    pub event_path: Option<String>,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub firmware: Option<String>,
    pub battery: Option<Battery>,
    pub capabilities: Option<Capabilities>,
    pub profile: Option<u8>,
    pub last_activity_seconds_ago: Option<u64>,
    pub audio: Option<Audio>,
    pub control_id: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Identifying,
    Authenticating,
    Encrypting,
    AwaitingApproval,
    Starting,
    Connected,
}

pub(crate) const UNCERTIFIED_DEVICE: &str = "Uncertified device";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Device,
    Chatpad,
}

impl Permission {
    pub fn advice(self) -> &'static str {
        match self {
            Self::Device => "Approve only if you started pairing and trust this device.",
            Self::Chatpad => "Allowing Chatpad lets this device type and send keyboard shortcuts.",
        }
    }

    pub fn warning(self) -> String {
        format!("{UNCERTIFIED_DEVICE}. {}", self.advice())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Approval {
    pub kind: Permission,
    pub request: String,
}

impl Approval {
    pub fn instructions(&self, suffix: &str) -> String {
        format!(
            "{} Run xax approve {}{suffix} or xax deny {}{suffix}.",
            self.kind.warning(),
            self.request,
            self.request
        )
    }
}

#[derive(Serialize, Deserialize)]
pub struct Device {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<crate::trust::Issuer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<Approval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chatpad_enabled: Option<bool>,
    #[serde(default = "rumble_on")]
    pub rumble_enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accessory_keep_awake: Option<bool>,
    pub slot: u8,
    pub nickname: Option<String>,
    pub state: State,
    pub encrypted: bool,
    pub authentication: Option<u8>,
    pub associated_seconds: u64,
    pub signal_dbm: Option<i8>,
    pub wireless: Option<Wireless>,
    #[serde(flatten)]
    pub endpoint: Endpoint,
    pub accessories: Vec<Endpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PairingFeedback {
    Verifying,
    AwaitingApproval,
    Denied,
    Paired { slot: u8, name: String },
    TimedOut,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryAction {
    Restart,
    Resync,
}

impl RetryAction {
    pub(crate) fn prompt(self, seconds: u64) -> String {
        match self {
            Self::Restart => format!(
                "Controller address learned. Turn the same controller off and back on now, then hold sync again until the light flashes rapidly ({seconds}s left)."
            ),
            Self::Resync => format!(
                "Hold sync again on the same controller until the light flashes rapidly ({seconds}s left). Turn it on if needed."
            ),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Wifi,
    DirectUsb,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct InputTiming {
    pub max_queue_us: Option<u64>,
    pub max_work_us: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retry {
    ChannelChange,
    InterfaceChange,
    LinkChange,
    NextCheck,
}

impl std::fmt::Display for Retry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ChannelChange => "Waiting for a compatible channel",
            Self::InterfaceChange => "Waiting for the radio to become available",
            Self::LinkChange => "Will retry when the Wi-Fi link changes",
            Self::NextCheck => "Retrying automatically",
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum WifiState {
    Starting,
    WaitingForNetwork,
    WaitingForDisconnect,
    Blocked,
    Standby,
    Recovering,
    Suspended,
    Failed { reason: String, retry: Retry },
}

impl std::fmt::Display for WifiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Starting => "Starting Wi-Fi session",
            Self::WaitingForNetwork => "Waiting for Wi-Fi to settle",
            Self::WaitingForDisconnect => "Waiting for Wi-Fi to disconnect",
            Self::Blocked => "Waiting for the radio to be unblocked",
            Self::Standby => "Standby, Xbox receiver preferred",
            Self::Recovering => "Rechecking Wi-Fi after a network change",
            Self::Suspended => "Waiting for resume",
            Self::Failed { reason, retry } => return write!(f, "{reason}. {retry}"),
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wifi_service: Option<WifiState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_timing: Option<InputTiming>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_profile: Option<TimingProfile>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub live_controllers: std::collections::BTreeMap<u8, TimingProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    #[serde(default = "rumble_on")]
    pub global_rumble: bool,
    pub connected: usize,
    pub pairing: bool,
    pub pairing_seconds: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pairing_restart_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_resync_seconds: Option<u64>,
    pub pairing_feedback: Option<PairingFeedback>,
    pub devices: Vec<Device>,
    pub channel: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_optimization: Option<ChannelOptimization>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passive_channel: Option<PassiveChannel>,
    pub usb: Option<usb::Stats>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offline: Vec<Offline>,
}

impl Snapshot {
    pub(crate) fn busy_for_diagnostics(&self) -> bool {
        // Pairing closes to new candidates once a reply is sent. The
        // selected pad may have no slot yet, or lose it during recovery.
        self.connected > 0
            || !self.devices.is_empty()
            || self.pairing
            || self.pairing_seconds > 0
            || self.pairing_restart_seconds.is_some_and(|s| s > 0)
            || self.pairing_resync_seconds.is_some_and(|s| s > 0)
            || matches!(
                self.pairing_feedback,
                Some(PairingFeedback::Verifying | PairingFeedback::AwaitingApproval)
            )
    }
}

// Older drivers always allowed rumble and omitted both settings.
fn rumble_on() -> bool {
    true
}

#[derive(Serialize)]
struct Adapter {
    port: String,
    name: &'static str,
    product_id: Option<String>,
    online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    driver_version: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    version_mismatch: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    wifi_service: Option<WifiState>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    radio_blocked: bool,
    error: Option<String>,
    #[serde(flatten)]
    snapshot: Option<Snapshot>,
}

#[derive(Serialize)]
struct Report {
    adapters: Vec<Adapter>,
}

#[derive(Default)]
pub struct Options {
    port: Option<String>,
    slot: Option<u8>,
    watch: bool,
    json: bool,
}

pub(crate) fn version_mismatch(driver: &str) -> bool {
    // Compare revisions only when both builds know their commit.
    driver
        .split_whitespace()
        .zip(crate::VERSION.split_whitespace())
        .any(|(running, cli)| running != cli)
}

impl Options {
    pub fn parse<'a>(mut args: impl Iterator<Item = &'a str>) -> Option<Self> {
        let mut options = Self::default();
        while let Some(arg) = args.next() {
            match arg {
                "--watch" if !options.watch => options.watch = true,
                "--json" if !options.json => options.json = true,
                "--port" if options.port.is_none() => {
                    let port = args.next()?;
                    if port.is_empty() || port.starts_with('-') {
                        return None;
                    }
                    options.port = Some(port.to_owned());
                }
                s if options.slot.is_none() && s.bytes().all(|b| b.is_ascii_digit()) => {
                    let slot = s.parse().ok()?;
                    if !(1..=crate::session::MAX_SLOTS).contains(&slot) {
                        return None;
                    }
                    options.slot = Some(slot);
                }
                _ => return None,
            }
        }
        Some(options)
    }

    fn write(
        &self,
        out: &mut impl Write,
        terminal: bool,
        adapters: Vec<usb::Adapter>,
        read: impl Fn(&str) -> io::Result<Snapshot>,
    ) -> io::Result<()> {
        let mut report = Report {
            adapters: Vec::with_capacity(adapters.len()),
        };
        let mut include = |port: &str, adapter: Option<&usb::Adapter>| {
            let mut reply = read(port);
            let mut radio_blocked = false;
            if reply.is_err()
                && let Some(blocked) = adapter.and_then(usb::Adapter::radio_block)
            {
                radio_blocked = true;
                reply = Err(blocked);
            }
            if let Ok(snapshot) = &mut reply
                && let Some(slot) = self.slot
            {
                snapshot.devices.retain(|d| d.slot == slot);
                snapshot.offline.retain(|d| d.slot == slot);
            }
            let wifi_service = reply.as_mut().ok().and_then(|s| s.wifi_service.take());
            let driver_version = reply.as_mut().ok().and_then(|s| s.driver_version.take());
            let version_mismatch = driver_version.as_deref().is_some_and(version_mismatch);
            let online = reply.is_ok() && wifi_service.is_none();
            report.adapters.push(Adapter {
                name: adapter.map_or(
                    "Xbox Wireless over Wi-Fi (experimental)",
                    usb::Adapter::name,
                ),
                port: port.to_owned(),
                product_id: adapter.map(|a| a.pid.clone()),
                online,
                driver_version,
                version_mismatch,
                wifi_service,
                radio_blocked,
                error: reply.as_ref().err().map(|e| match e.kind() {
                    io::ErrorKind::ConnectionRefused if adapter.is_none() => {
                        "No active Wi-Fi session. Check xax wifi status.".into()
                    }
                    io::ErrorKind::ConnectionRefused => {
                        "No status socket. Check that the updated Xax driver is running.".into()
                    }
                    _ => e.to_string(),
                }),
                snapshot: reply.ok().filter(|_| online),
            });
        };
        if let Some(port) = self.port.as_ref().filter(|p| crate::session::wifi::port(p)) {
            include(port, None);
        }
        for a in adapters {
            if self.port.as_ref().is_none_or(|port| port == &a.port) {
                include(&a.port, Some(&a));
            }
        }
        if self.json {
            serde_json::to_writer(&mut *out, &report)?;
            writeln!(out)?;
        } else {
            if self.watch && terminal {
                write!(out, "\x1b[H\x1b[2J")?;
            }
            if report.adapters.is_empty() {
                match &self.port {
                    Some(port) => writeln!(out, "No Xbox Wireless Adapter at {port}.")?,
                    None => writeln!(out, "No supported Xbox Wireless Adapter detected.")?,
                }
            }
            for (i, a) in report.adapters.iter().enumerate() {
                if i > 0 {
                    writeln!(out)?;
                }
                a.display(out, self.slot)?;
            }
        }
        out.flush()
    }

    // Resolve the default on each refresh. A watch follows handoffs while
    // an explicit Wi-Fi port remains independent of USB discovery.
    fn refresh(
        &self,
        discover: impl FnOnce() -> io::Result<Vec<usb::Adapter>>,
        automatic: impl FnOnce(&[usb::Adapter]) -> io::Result<Option<String>>,
    ) -> io::Result<(Self, Vec<usb::Adapter>)> {
        let adapters = if self.port.as_deref().is_some_and(crate::session::wifi::port) {
            Vec::new()
        } else {
            discover()?
        };
        let port = match &self.port {
            Some(port) => Some(port.clone()),
            None => automatic(&adapters)?,
        };
        Ok((Self { port, ..*self }, adapters))
    }

    pub fn run(&self) -> io::Result<()> {
        let stop = crate::stop_signals()?;
        let mut out = io::stdout().lock();
        let terminal = out.is_terminal();
        while !stop.load(Ordering::Relaxed) {
            let next = Instant::now() + Duration::from_secs(1);
            let (current, adapters) =
                self.refresh(usb::adapters, crate::session::wifi::automatic_port)?;
            if let Err(e) = current.write(&mut out, terminal, adapters, read) {
                if e.kind() == io::ErrorKind::BrokenPipe {
                    break;
                }
                return Err(e);
            }
            if !self.watch {
                break;
            }
            thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        Ok(())
    }
}
