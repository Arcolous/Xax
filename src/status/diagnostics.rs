// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Public, read-only measurements. Peer addresses and internal timers stay in the driver.
use serde::{Deserialize, Serialize};

// Leave room in a single status reply for all 16 slots and their accessories.
pub(crate) const HEALTH_SAMPLES: usize = 8;

#[derive(Serialize, Deserialize)]
pub struct ChannelOptimization {
    pub last_change: Option<ChannelChange>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum ChannelQuality {
    Stable = 1,
    Degraded = 2,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct PassiveChannel {
    pub quality: Option<ChannelQuality>,
    pub windows: u64,
    pub stalled_windows: u64,
    pub link_losses: u64,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct ChannelChange {
    pub ms_ago: u64,
    pub from_channel: u8,
    pub to_channel: u8,
    pub reason: ChannelReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelReason {
    RepeatedLoss,
    WakeGaps,
    AudioDelivery,
}

#[derive(Serialize, Deserialize)]
pub struct SignalSample {
    pub ms_ago: u64,
    pub dbm: i8,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct InputSizeMismatch {
    pub count: u64,
    pub advertised: usize,
    pub received: usize,
}

#[derive(Serialize, Deserialize)]
pub struct Wireless {
    pub packets: u64,
    pub last_packet_ms_ago: Option<u64>,
    pub signal_history: Vec<SignalSample>,
    pub input_reports: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_size_mismatch: Option<InputSizeMismatch>,
    pub last_report_ms_ago: Option<u64>,
    pub report_interval_us: Option<u64>,
    pub max_report_interval_us: Option<u64>,
    pub driver_delay: Option<DriverDelay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_audio_periods: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_delivery: Option<AudioDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_polling: Option<WifiPolling>,
    #[serde(flatten)]
    pub history: History,
}

// Submission to the Wi-Fi driver does not imply an over-the-air ACK.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct AudioDelivery {
    pub submitted: u64,
    pub with_rumble: u64,
    // Matched reports only. Drivers can omit statuses altogether.
    #[serde(default)]
    pub stereo_acked: u64,
    #[serde(default)]
    pub stereo_unacked: u64,
    #[serde(default)]
    pub stereo_assisted: u64,
    pub superseded: u64,
    pub expired: u64,
    pub queue_full: u64,
    pub oversized: u64,
}

impl AudioDelivery {
    pub fn dropped(self) -> u64 {
        self.superseded + self.expired + self.queue_full + self.oversized
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct WifiPolling {
    pub window_ms: u64,
    pub wake_hz: f64,
    pub report_hz: f64,
    pub intervals: usize,
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
}

#[derive(Serialize, Deserialize)]
pub struct DriverDelay {
    pub samples: usize,
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
}

#[derive(Serialize, Deserialize)]
pub struct History {
    pub reconnects: u64,
    pub last_reconnect: Option<Recovery>,
    pub recent_disconnects: Vec<Disconnect>,
    #[serde(default)]
    pub health_history: Vec<HealthSample>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct HealthSample {
    pub ms_ago: u64,
    pub window_ms: u64,
    pub channel: u8,
    pub signal_dbm: Option<i8>,
    pub report_hz: f64,
    pub max_report_interval_us: Option<u64>,
    pub max_driver_delay_us: Option<u64>,
    pub wake_hz: Option<f64>,
    pub max_wake_interval_us: Option<u64>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Recovery {
    pub association_ms: u64,
    pub ready_ms: u64,
    pub input_gap_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct Disconnect {
    pub slot: u8,
    pub channel: Option<u8>,
    pub ms_ago: u64,
    pub reason: String,
    pub signal_dbm: Option<i8>,
    pub signal_age_ms: Option<u64>,
    pub packet_age_ms: Option<u64>,
    pub report_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_polling: Option<WifiPolling>,
}

#[derive(Serialize, Deserialize)]
pub struct Offline {
    pub slot: u8,
    #[serde(flatten)]
    pub history: History,
}
