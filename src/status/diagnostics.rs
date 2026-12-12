//! Public, read-only measurements. Peer addresses and internal timers stay in the driver.
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct SignalSample {
    pub ms_ago: u64,
    pub dbm: i8,
}

#[derive(Serialize, Deserialize)]
pub struct Wireless {
    pub packets: u64,
    pub last_packet_ms_ago: Option<u64>,
    pub signal_history: Vec<SignalSample>,
    pub input_reports: u64,
    pub last_report_ms_ago: Option<u64>,
    pub report_interval_us: Option<u64>,
    pub max_report_interval_us: Option<u64>,
    pub driver_delay: Option<DriverDelay>,
    #[cfg(feature = "experimental-wifi")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_polling: Option<WifiPolling>,
    #[serde(flatten)]
    pub history: History,
}

#[cfg(feature = "experimental-wifi")]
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
    pub ms_ago: u64,
    pub reason: String,
    pub signal_dbm: Option<i8>,
    pub signal_age_ms: Option<u64>,
    pub packet_age_ms: Option<u64>,
    pub report_age_ms: Option<u64>,
    #[cfg(feature = "experimental-wifi")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wifi_polling: Option<WifiPolling>,
}

#[derive(Serialize, Deserialize)]
pub struct Offline {
    pub slot: u8,
    #[serde(flatten)]
    pub history: History,
}
