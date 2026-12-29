// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Narrow, root-only view of an already running session. This module has
//! no firmware path, driver binding or transport startup capability.
use super::*;
use crate::radio::UsbBoot;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;

#[derive(Debug, Serialize, Deserialize)]
struct Device {
    state: status::State,
    vendor: Option<u16>,
    product: Option<u16>,
    version: Option<[u16; 4]>,
    encrypted: bool,
    signal_dbm: Option<i8>,
    packets: Option<u64>,
    reports: Option<u64>,
    last_report_ms_ago: Option<u64>,
    max_report_interval_us: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::session::wifi) struct Sample {
    pub channel: u8,
    pub usb: Option<usb::Stats>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot: Option<UsbBoot>,
    // Only for an idle receiver with pairing closed. A missing field in
    // older reports must not be interpreted as an expired scan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_remaining_ms: Option<u32>,
    devices: Vec<Device>,
    // Measured by the session. Even short states between two polls survive.
    pub milestones: Vec<(u64, Step)>,
    pub lost: u32,
    pub failures: Vec<(u64, Reason)>,
}

struct Window {
    polled: Instant,
    events: Vec<(Instant, Result<Step, Reason>)>,
    lost: u32,
}

thread_local! {
    static WINDOW: RefCell<Option<Window>> = const { RefCell::new(None) };
}

fn record(event: Result<Step, Reason>) {
    WINDOW.with_borrow_mut(|slot| {
        let Some(window) = slot else { return };
        let now = Instant::now();
        if now.duration_since(window.polled) > Duration::from_secs(2) {
            *slot = None;
        } else if window.events.len() < 64 {
            window.events.push((now, event));
        } else {
            window.lost = window.lost.saturating_add(1);
        }
    });
}

pub(in crate::session) fn associated() {
    record(Ok(Step::Association));
}
pub(in crate::session) fn installed() {
    record(Ok(Step::Encryption));
}

pub(super) fn observe(event: &Evidence) {
    match event {
        Evidence::Step { step }
            if matches!(
                step,
                Step::Hello
                    | Step::Metadata
                    | Step::Authentication
                    | Step::IdentityVerified
                    | Step::SecurityFinished
                    | Step::Confirmed
                    | Step::ProtectedMetadata
                    | Step::ProtectedCapabilities
                    | Step::Input
            ) =>
        {
            record(Ok(*step))
        }
        Evidence::Failure { reason } => record(Err(*reason)),
        _ => (),
    }
}

fn version(text: &str) -> Option<[u16; 4]> {
    let mut v = text.split('.');
    let numbers = [
        v.next()?.parse().ok()?,
        v.next()?.parse().ok()?,
        v.next()?.parse().ok()?,
        v.next()?.parse().ok()?,
    ];
    v.next().is_none().then_some(numbers)
}

impl Sample {
    pub fn reports(&self) -> Option<u64> {
        match self.devices.as_slice() {
            [d] if d.encrypted => d.reports,
            _ => None,
        }
    }
    pub fn unambiguous(&self) -> bool {
        self.devices.len() <= 1 && self.lost == 0
    }

    fn project(snapshot: status::Snapshot, now: Instant) -> Self {
        let mut sample = Self {
            channel: snapshot.channel.unwrap_or_default(),
            usb: snapshot.usb,
            boot: None,
            scan_remaining_ms: None,
            devices: snapshot
                .devices
                .into_iter()
                .map(|d| Device {
                    state: d.state,
                    vendor: d
                        .endpoint
                        .vendor_id
                        .as_deref()
                        .and_then(|s| u16::from_str_radix(s, 16).ok()),
                    product: d
                        .endpoint
                        .product_id
                        .as_deref()
                        .and_then(|s| u16::from_str_radix(s, 16).ok()),
                    version: d.endpoint.firmware.as_deref().and_then(version),
                    encrypted: d.encrypted,
                    signal_dbm: d.signal_dbm,
                    packets: d.wireless.as_ref().map(|w| w.packets),
                    reports: d.wireless.as_ref().map(|w| w.input_reports),
                    last_report_ms_ago: d.wireless.as_ref().and_then(|w| w.last_report_ms_ago),
                    max_report_interval_us: d
                        .wireless
                        .as_ref()
                        .and_then(|w| w.max_report_interval_us),
                })
                .collect(),
            milestones: Vec::new(),
            failures: Vec::new(),
            lost: 0,
        };
        WINDOW.with_borrow_mut(|slot| {
            let old = slot.replace(Window {
                polled: now,
                events: Vec::new(),
                lost: 0,
            });
            if let Some(old) =
                old.filter(|w| now.saturating_duration_since(w.polled) <= Duration::from_secs(2))
            {
                sample.lost = old.lost;
                for (at, event) in old.events {
                    let age = now.saturating_duration_since(at).as_micros() as u64;
                    match event {
                        Ok(step) => sample.milestones.push((age, step)),
                        Err(reason) => sample.failures.push((age, reason)),
                    }
                }
            }
        });
        sample
    }

    pub fn show(&self, us: u64, verbose: bool) {
        for &(age, step) in &self.milestones {
            println!("  +{} µs  {}", us.saturating_sub(age), step.milestone());
        }
        for &(age, reason) in &self.failures {
            println!(
                "  +{} µs  {}",
                us.saturating_sub(age),
                reason.failure_label()
            );
        }
        if self.lost != 0 {
            println!("  {} session events omitted", self.lost);
        }
        if verbose {
            println!(
                "  +{us} µs  channel {}  {:?}  {:?}",
                self.channel, self.devices, self.usb
            );
            if let Some(ms) = self.scan_remaining_ms {
                println!("    Saved-controller scan remaining  {ms} ms");
            }
        }
    }
}

// Never log or return the enclosing tuple in the evidence stream. Only
// the address filter in the observer needs the first element.
pub(in crate::session) fn telemetry(
    mac: Mac,
    snapshot: status::Snapshot,
    boot: Option<UsbBoot>,
    scan: Option<Duration>,
) -> io::Result<String> {
    let idle = !snapshot.pairing && snapshot.devices.is_empty() && snapshot.connected == 0;
    let mut sample = Sample::project(snapshot, Instant::now());
    if sample.usb.is_some() {
        sample.boot = boot;
        if idle {
            sample.scan_remaining_ms = Some(
                scan.unwrap_or_default()
                    .as_millis()
                    .try_into()
                    .unwrap_or(u32::MAX),
            );
        }
    }
    serde_json::to_string(&(mac, sample)).map_err(io::Error::other)
}

pub(super) fn poll(port: &str, target: Mac) -> io::Result<Sample> {
    let response = control_socket::request(control_socket::adapter(port)?, "diagnostic-sample")
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                "live comparison requires the same version of Xax running on the target",
            )
        })?;
    let (mac, sample): (Mac, Sample) =
        serde_json::from_str(&response).map_err(|_| io::ErrorKind::InvalidData)?;
    if mac != target || !interface::CHANNELS.contains(&sample.channel) {
        return Err(station_changed());
    }
    Ok(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_idle_direct_sessions_report_the_remaining_scan_window() -> io::Result<()> {
        for (usb, pairing, remaining, expected) in [
            (true, false, Some(Duration::from_millis(3250)), Some(3250)),
            (true, false, None, Some(0)),
            (true, true, Some(Duration::from_secs(4)), None),
            (false, false, None, None),
        ] {
            let snapshot = status::Snapshot {
                pairing,
                usb: usb.then(usb::Stats::default),
                ..Default::default()
            };
            let json = telemetry([0; 6], snapshot, Some(UsbBoot::XoneResident), remaining)?;
            let (_, sample): (Mac, Sample) = serde_json::from_str(&json)?;
            assert_eq!(sample.scan_remaining_ms, expected);
            assert_eq!(sample.boot, usb.then_some(UsbBoot::XoneResident));
            let mut old = serde_json::to_value(&sample)?;
            for key in ["boot", "scan_remaining_ms"] {
                old.as_object_mut().unwrap().remove(key);
            }
            let old: Sample = serde_json::from_value(old)?;
            assert_eq!((old.boot, old.scan_remaining_ms), (None, None));
        }
        Ok(())
    }

    #[test]
    fn session_observation_is_opt_in_expires_and_cannot_leak_the_status_snapshot() -> io::Result<()>
    {
        let now = Instant::now();
        associated();
        let initial = Sample::project(Default::default(), now);
        assert!(initial.milestones.is_empty());
        associated();
        installed();
        super::super::confirmed();
        super::super::metadata(true, 286, true);
        super::super::delivered();
        let device = status::Device {
            issuer: None,
            approval: None,
            chatpad_enabled: None,
            rumble_enabled: true,
            accessory_keep_awake: Some(true),
            slot: 1,
            nickname: Some("sentinel_owner".into()),
            state: status::State::Connected,
            encrypted: true,
            authentication: None,
            associated_seconds: 1,
            signal_dbm: Some(-57),
            wireless: None,
            endpoint: status::Endpoint {
                name: "sentinel_controller".into(),
                event_path: Some("/dev/input/sentinel_path".into()),
                control_id: Some("sentinel_id".into()),
                firmware: Some("4.8.0.0.sentinel_build".into()),
                product_id: Some("sentinel_id".into()),
                ..Default::default()
            },
            accessories: vec![],
        };
        let address = [0x62, 1, 2, 3, 4, 5];
        let response = telemetry(
            address,
            status::Snapshot {
                channel: Some(36),
                devices: vec![device],
                usb: Some(usb::Stats {
                    resets: 2,
                    ..Default::default()
                }),
                pairing_feedback: Some(status::PairingFeedback::Paired {
                    slot: 1,
                    name: "sentinel_pair".into(),
                }),
                ..Default::default()
            },
            Some(UsbBoot::Mt76x2uTakeover),
            Some(Duration::from_secs(10)),
        )?;
        assert!(!response.contains("sentinel"));
        let (filter, sample): (Mac, Sample) = serde_json::from_str(&response)?;
        assert_eq!(filter, address);
        assert_eq!(sample.boot, Some(UsbBoot::Mt76x2uTakeover));
        assert_eq!(sample.scan_remaining_ms, None);
        assert_eq!(
            sample.milestones.iter().map(|x| x.1).collect::<Vec<_>>(),
            [
                Step::Association,
                Step::Encryption,
                Step::Confirmed,
                Step::ProtectedMetadata,
                Step::Input
            ]
        );
        assert_eq!(sample.usb.unwrap().resets, 2);
        let public = serde_json::to_string(&Evidence::Live { sample })?;
        for secret in [
            "sentinel",
            "/dev/",
            "[98,1,2,3,4,5]",
            "nickname",
            "uuid",
            "firmware",
            "key",
        ] {
            assert!(!public.contains(secret));
        }
        for _ in 0..70 {
            associated()
        }
        let bounded = Sample::project(Default::default(), Instant::now());
        assert_eq!(bounded.milestones.len(), 64);
        assert_eq!(bounded.lost, 6);
        associated();
        assert!(
            Sample::project(Default::default(), Instant::now() + Duration::from_secs(5))
                .milestones
                .is_empty()
        );
        Ok(())
    }
}
