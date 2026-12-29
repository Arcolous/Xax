// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Shareable measurements. Keep private radio and enrollment identifiers
//! out of both the status socket and the diagnostic projection.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingMode {
    Dedicated,
    Shared,
    Independent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingContext {
    pub mode: TimingMode,
    pub channel: u8,
    pub group_owner: bool,
    pub station_lowered: bool,
    pub driver_rate: bool,
    pub vendor: u16,
    pub product: u16,
    pub firmware: [u16; 4],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplyTiming {
    pub report_us: u32,
    pub interval_us: u32,
    pub delay_us: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timings {
    pub active: Option<ReplyTiming>,
    pub idle: Option<ReplyTiming>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingProfile {
    pub context: TimingContext,
    pub replies: Timings,
    /// Observed report period during a confirmed direct-reply session.
    /// Omit for stored offsets to keep existing v1 signatures stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_report_us: Option<u32>,
}
