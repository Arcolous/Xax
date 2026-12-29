// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Common relative timing summary for guided trials and passive session
//! observations. Keep transport, band and failed attempts distinguishable.
use super::*;
use crate::radio::UsbBoot;
use evidence::{Assessment, ResultSummary};
use std::collections::BTreeMap;

#[derive(Default)]
struct Trials {
    pass: u32,
    failed_setup: u32,
    connections: u32,
    confirmed: u32,
    discovered: u32,
    inputs: u32,
    first_us: Option<(u64, u64)>,
    reports: Option<u64>,
}

impl Trials {
    fn scan_only(&self) -> bool {
        self.connections == 0 && self.confirmed == 0 && self.reports.is_none()
    }
    fn comparable(&self, other: &Self) -> bool {
        // A dwell while scanning a channel is not a controller trial.
        self.confirmed > 0 && other.confirmed > 0
    }
    fn time(&self) -> String {
        match self.first_us {
            Some((lo, hi)) if lo == hi => format!("{lo} µs"),
            Some((lo, hi)) => format!("{lo}–{hi} µs"),
            None => "unobserved".into(),
        }
    }
}

// An observer can hear both directions on one channel and only beacons
// on another. Never use coverage of a scan dwell to judge a different band.
#[derive(Default)]
struct Coverage {
    headers: u64,
    beacons: u64,
    uplink: u64,
    protected: u64,
    ended_early: bool,
}

impl Coverage {
    fn add(&mut self, s: &air::Summary) {
        self.headers += u64::from(s.records);
        self.beacons += u64::from(s.beacons);
        self.uplink += u64::from(s.to_ap);
        self.protected += u64::from(s.protected_to_ap);
        self.ended_early |= s.observer_limit || s.limited;
    }
    fn description(&self) -> String {
        let mut text = if self.headers == 0 {
            "no matching headers".into()
        } else if self.headers == self.beacons {
            format!("{} beacons only", self.headers)
        } else if self.uplink == 0 {
            // Older reports have directional totals but no beacon count.
            format!("{} headers, no controller uplinks", self.headers)
        } else {
            format!(
                "{} headers, {} protected uplinks",
                self.headers, self.protected
            )
        };
        if self.ended_early {
            text.push_str(" (capture limit reached)");
        }
        text
    }
}

#[derive(Default)]
pub(super) struct Overview {
    rows: BTreeMap<(bool, u8), Trials>,
    current: Option<(bool, u8)>,
    confirmed: Option<u64>,
    discovered: bool,
    trials: Vec<(u64, u64)>,
    host: Vec<u64>,
    last_usb: Option<[u64; 5]>,
    usb_changed: bool,
    coverage: BTreeMap<u8, Coverage>,
    boot: Option<UsbBoot>,
    initial_scan_ms: Option<u32>,
    receiver: bool,
}

impl Overview {
    fn step(&mut self, us: u64, step: Step) {
        let Some(key) = self.current else { return };
        match step {
            Step::Association => {
                self.confirmed = None;
                self.rows.entry(key).or_default().connections += 1;
            }
            Step::Confirmed => {
                self.confirmed = Some(us);
                self.discovered = false;
                self.rows.entry(key).or_default().confirmed += 1;
            }
            Step::ProtectedMetadata | Step::ProtectedCapabilities
                if self.confirmed.is_some() && !self.discovered =>
            {
                self.rows.entry(key).or_default().discovered += 1;
                self.discovered = true;
            }
            Step::Input => {
                if let Some(delay) = self.confirmed.take().and_then(|t| us.checked_sub(t)) {
                    let row = self.rows.entry(key).or_default();
                    row.inputs += 1;
                    let range = row.first_us.get_or_insert((delay, delay));
                    range.0 = range.0.min(delay);
                    range.1 = range.1.max(delay);
                }
            }
            _ => (),
        }
    }

    pub fn observe(&mut self, us: u64, event: &Evidence) {
        match event {
            Evidence::Receiver { .. } => self.receiver = true,
            Evidence::Plan { config } => {
                self.current = Some((false, config.channel));
                self.confirmed = None;
            }
            Evidence::Step { step } => self.step(us, *step),
            Evidence::Failure { .. } | Evidence::End { .. } | Evidence::Overflow { .. } => {
                self.confirmed = None
            }
            Evidence::Host { at_us, event } => {
                use host::Event::*;
                if self.host.len() < 256
                    && matches!(
                        event,
                        McuResponse
                            | McuTimeout
                            | FirmwareError
                            | Timeout
                            | Reset
                            | Disconnect
                            | Suspend
                            | DriverError
                            | Power {
                                suspended: Some(true),
                                ..
                            }
                    )
                {
                    self.host.push(*at_us)
                }
            }
            Evidence::WirelessCapture { summary } if summary.independent => {
                self.coverage
                    .entry(summary.channel)
                    .or_default()
                    .add(summary);
            }
            Evidence::Live { sample } => {
                let key = (sample.usb.is_some(), sample.channel);
                if self.current != Some(key) || sample.lost > 0 {
                    self.confirmed = None
                }
                self.current = Some(key);
                let row = self.rows.entry(key).or_default();
                row.reports = row.reports.max(sample.reports());
                if let Some(s) = sample.usb {
                    if self.last_usb.is_none() {
                        self.boot = sample.boot;
                        self.initial_scan_ms = sample.scan_remaining_ms;
                    }
                    let counts = [
                        s.wlan_read_errors,
                        s.command_read_errors,
                        s.write_errors,
                        s.control_errors,
                        s.resets,
                    ];
                    if self
                        .last_usb
                        .replace(counts)
                        .is_some_and(|old| old != counts)
                    {
                        self.usb_changed = true
                    }
                }
                if sample.unambiguous() {
                    for &(age, step) in &sample.milestones {
                        if let Some(t) = us.checked_sub(age) {
                            self.step(t, step)
                        }
                    }
                } else {
                    self.confirmed = None
                }
            }
            _ => (),
        }
    }

    pub fn record(&mut self, a: &Assessment, r: &ResultSummary, now: u64) {
        let Some(plan) = a.config else { return };
        if a.goal == Goal::Radio || a.lost {
            return;
        }
        let row = self.rows.entry((false, plan.channel)).or_default();
        if r.grade == Grade::Pass {
            row.pass += 1
        } else if r.grade == Grade::Fail {
            if a.seen.contains(&Step::Confirmed) && a.first.is_none() {
                row.failed_setup += 1
            }
            if self.trials.len() < 128 {
                self.trials.push((a.start, now));
            }
        }
    }

    fn band_failure(&self) -> Option<usize> {
        let mut pass = [false; 2];
        let mut failed = [false; 2];
        for (&(direct, ch), row) in &self.rows {
            if !direct {
                let band = usize::from(ch > 14);
                pass[band] |= row.pass > 0;
                failed[band] |= row.failed_setup > 0;
            }
        }
        (0..2).find(|&i| failed[i] && !pass[i] && !failed[1 - i] && pass[1 - i])
    }

    pub fn show(&self) {
        if self.rows.is_empty() {
            return;
        }
        ui::section("Connection comparison");
        if let Some(boot) = self.boot {
            let label = match boot {
                UsbBoot::ColdUpload => "cold upload",
                UsbBoot::Mt76x2uTakeover => "upload after mt76x2u takeover",
                UsbBoot::XoneResident => "resident image after xone takeover",
                UsbBoot::Resident => "resident image",
            };
            println!("  Direct USB startup  {label}");
        }
        if let Some(ms) = self.initial_scan_ms {
            if ms == 0 {
                println!("  No saved-controller scan was running when observation started.");
            } else {
                println!("  Saved-controller scan had {ms} ms remaining when observation started.");
            }
        }
        if !self.coverage.is_empty() && self.coverage.values().all(|c| c.headers == 0) {
            println!(
                "  No matching independent headers on any sampled channel. Check radio startup, channel following and observer reception."
            );
        }
        let skipped = self
            .rows
            .iter()
            .filter(|((direct, _), r)| *direct && r.scan_only())
            .count();
        if skipped > 0 {
            println!(
                "  Direct USB observed on {skipped} channel(s) without a recorded connection."
            );
        }
        for (&(direct, ch), row) in &self.rows {
            if direct && row.scan_only() {
                continue;
            }
            let mode = if direct { "Direct USB" } else { "Linux Wi-Fi" };
            let time = row.time();
            println!(
                "  {mode} channel {ch}  |  {} associations, {} initial encryption replies submitted, {} protected discovery completions, {} first inputs. Reply submission to input {time}.",
                row.connections, row.confirmed, row.discovered, row.inputs
            );
            if let Some(n) = row.reports {
                println!("    Highest observed input report counter  {n}");
            }
            if let Some(air) = self.coverage.get(&ch) {
                println!("    Independent observer  {}", air.description());
                if air.protected == 0 && (row.inputs > 0 || row.reports.is_some_and(|n| n > 0)) {
                    println!(
                        "    Input was reported, but this capture cannot show the protected uplink."
                    );
                }
            }
            if row.pass + row.failed_setup > 0 {
                println!(
                    "    {} passed trials, {} failed between reply submission and input.",
                    row.pass, row.failed_setup
                );
            }
        }
        if let Some(i) = self.band_failure() {
            let bands = ["2.4 GHz", "5 GHz"];
            println!(
                "  In these trials setup failed after reply submission only on {}. {} passed. The channel alone does not establish the cause.",
                bands[i],
                bands[1 - i]
            );
        }
        if self
            .trials
            .iter()
            .any(|(a, b)| self.host.iter().any(|at| (a..=b).contains(&at)))
        {
            println!(
                "  A target driver, USB or power event overlapped a failed trial. Check the relative times."
            );
        }
        if self.usb_changed {
            println!(
                "  USB error or reset counters changed during observation. Check the sample timeline."
            )
        }
    }

    pub fn compare(&self, other: &Self) {
        ui::section("Cross-report comparison");
        let mut common = false;
        for (&(direct, ch), a) in &self.rows {
            if let Some(b) = other.rows.get(&(!direct, ch))
                && a.comparable(b)
            {
                common = true;
                let (wifi, usb) = if direct { (b, a) } else { (a, b) };
                println!(
                    "  Channel {ch}  |  First input after reply submission  Wi-Fi {}/{}  Direct USB {}/{}",
                    wifi.inputs, wifi.confirmed, usb.inputs, usb.confirmed
                );
                let (wifi_log, usb_log) = if direct { (other, self) } else { (self, other) };
                for (label, log, row) in [("Wi-Fi", wifi_log, wifi), ("Direct USB", usb_log, usb)] {
                    let air = log.coverage.get(&ch).map_or_else(
                        || "no independent capture".to_owned(),
                        Coverage::description,
                    );
                    println!("    {label}  {}  |  {air}", row.time());
                }
                if usb.inputs > 0 && wifi.failed_setup > 0 {
                    println!(
                        "  USB reached input on the same channel as a failed Wi-Fi setup. Confirm that both tests used the same hardware."
                    );
                }
            }
        }
        if !common {
            println!(
                "  No common channel with recorded encryption reply submissions on both backends. Band and backend effects cannot be separated."
            );
            for (wifi, usb) in [(self, other), (other, self)] {
                if wifi.receiver
                    && wifi.rows.keys().any(|&(direct, _)| !direct)
                    && let Some(((_, ch), _)) = usb.rows.iter().find(|((direct, ch), r)| {
                        *direct && r.inputs > 0 && !wifi.rows.contains_key(&(false, *ch))
                    })
                {
                    println!(
                        "  If permitted, repeat the receiver Wi-Fi test using --channel {ch} --capture."
                    );
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scanning_and_beacons_are_not_handshake_comparisons() {
        let scan = Trials::default();
        let connected = Trials {
            connections: 1,
            confirmed: 1,
            inputs: 1,
            ..Default::default()
        };
        assert!(scan.scan_only());
        assert!(!scan.comparable(&connected));
        assert!(!connected.comparable(&scan));
        assert!(connected.comparable(&Trials {
            confirmed: 1,
            ..Default::default()
        }));
        let mut overview = Overview::default();
        overview.observe(
            10,
            &Evidence::WirelessCapture {
                summary: air::Summary {
                    independent: true,
                    records: 495,
                    from_ap: 495,
                    beacons: 495,
                    channel: 165,
                    ..Default::default()
                },
            },
        );
        assert_eq!(overview.coverage[&165].description(), "495 beacons only");
        for independent in [false, true, true] {
            overview.observe(
                20,
                &Evidence::WirelessCapture {
                    summary: air::Summary {
                        independent,
                        records: 120,
                        to_ap: 70,
                        protected_to_ap: 33,
                        channel: 1,
                        ..Default::default()
                    },
                },
            );
        }
        assert_eq!(
            overview.coverage[&1].description(),
            "240 headers, 66 protected uplinks"
        );
        assert_eq!(overview.coverage[&165].description(), "495 beacons only");
        assert!(overview.rows.is_empty());
    }

    #[test]
    fn old_or_partial_captures_cannot_imply_beacons_or_a_missing_link() {
        let mut air = Coverage::default();
        assert_eq!(air.description(), "no matching headers");
        air.add(&air::Summary {
            records: 495,
            from_ap: 495,
            ..Default::default()
        });
        assert_eq!(air.description(), "495 headers, no controller uplinks");
        air.add(&air::Summary {
            observer_limit: true,
            records: 1,
            beacons: 1,
            from_ap: 1,
            ..Default::default()
        });
        assert_eq!(
            air.description(),
            "496 headers, no controller uplinks (capture limit reached)"
        );
    }

    #[test]
    fn only_distinct_failures_on_tested_wifi_bands_warrant_a_band_finding() {
        let mut overview = Overview::default();
        overview.rows.entry((false, 1)).or_default().failed_setup = 1;
        assert_eq!(overview.band_failure(), None);
        overview.rows.entry((true, 36)).or_default().pass = 1;
        assert_eq!(overview.band_failure(), None);
        overview.rows.entry((false, 36)).or_default().pass = 2;
        assert_eq!(overview.band_failure(), Some(0));
        overview.rows.entry((false, 1)).or_default().pass = 1;
        assert_eq!(overview.band_failure(), None);
    }
}
