// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Select one policy when the radio is discovered. Vendor modules only
//! consume the device identity and the advertised capabilities. They never
//! open a socket, probe a card by transmitting, or run on the packet path.
//!
//! To add a hardware exception, register a disjoint rule in CARD_RULES and
//! test both the target and a nearby non-match. Keep channel, role and
//! live link validation in interface, including the checks after a roam.
mod device;
mod intel;
mod mediatek;
mod qualcomm;

use super::adaptive::Permissions;
use std::fmt;

#[cfg(test)]
pub(super) use mediatek::queues;
#[cfg(all(test, xax_wake_lab))]
pub(super) use mediatek::require_mt7922;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Bus {
    Pci,
    Usb,
}

#[derive(Default)]
pub(super) struct Device {
    pub driver: Option<String>,
    pub bus: Option<Bus>,
    pub vendor: Option<String>,
    pub product: Option<String>,
}

// These are independent observations. A driver may advertise AP power
// save without allowing userspace to install a station, or vice versa.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct TxCapabilities {
    pub new_station: bool,
    pub ap_uapsd: bool,
    pub basic_rates: [bool; 2],
    // Private control protocol plus 24 Mb/s support, per Xbox band.
    #[serde(default)]
    pub stereo_rates: [bool; 2],
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stereo_18_5ghz: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stereo_36_5ghz: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stereo_54_5ghz: bool,
}

impl TxCapabilities {
    pub fn can_use_uapsd(self) -> bool {
        self.new_station && self.ap_uapsd
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SharedRole {
    Automatic,
    RequireGroupOwner(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReceptionCheck {
    Standard,
    BeforeSharing(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ControllerDelivery {
    HostManaged,
    DriverUapsd,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Feedback {
    MonitorOnly,
    TryNl80211,
}

// The socket filter and frame decoder must agree on allowed TX reports.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MonitorLayout {
    Reference,
    // Same radiotap fields as Reference. An encryption failure report
    // can include four bytes of USB padding after the management frame.
    SlimReceiver,
    Extended,
}

// An observation for the probe only. Wake eligibility is based on the
// actual interface role, advertised triggers and hardware wake policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WakeHint {
    AssociationEvents,
    NoKnownTrigger,
    Unknown,
}

impl fmt::Display for WakeHint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AssociationEvents => "Expected (driver requests AP association events)",
            Self::NoKnownTrigger => "Experimental (no known AP association wake trigger)",
            Self::Unknown => "Experimental (driver behavior unknown)",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct RadioPolicy {
    pub adapt: Permissions,
    pub lower_idle_station: bool,
    pub wake_hint: WakeHint,
    pub shared_role: SharedRole,
    pub reception: ReceptionCheck,
    pub delivery: ControllerDelivery,
    pub driver_rate: bool,
    pub wake_recovery: bool,
    pub series_wake_replies: bool,
    // Shared 5 GHz recovery measured on an original Xbox One (02d1).
    pub xbox_one_recovery: bool,
    pub fixed_stereo: [bool; 2],
    // Set only on an admitted, monitored second-channel audio trial.
    pub split_stereo: bool,
    pub stereo_18_5ghz: bool,
    pub stereo_36_5ghz: bool,
    // Measured private voice queue and its optional 54 Mb/s rate.
    pub stereo_txq_5ghz: bool,
    pub prepare_first_pairing: bool,
    pub retry_missed_pairing: bool,
    pub feedback: Feedback,
    pub monitor: MonitorLayout,
    pub diagnostics: bool,
    pub prioritize_input: bool,
}

impl RadioPolicy {
    // A monitored split can lose several wakes at a time even with
    // pinned controller timing. Allow stereo feedback independently of
    // rate and setup trials. Only host-managed peers can use the reports.
    pub(super) fn observe_stereo(self) -> bool {
        self.wake_recovery
            && (self.split_stereo || self.adapt.timing || self.fixed_stereo.contains(&true))
    }

    pub(super) fn retry_missed(self, adaptive: bool) -> bool {
        self.retry_missed_pairing || adaptive
    }

    // Both reference radios have measured monitor layouts and reply timing.
    pub const REFERENCE: Self = Self {
        adapt: Permissions::PINNED,
        lower_idle_station: false,
        wake_hint: WakeHint::Unknown,
        shared_role: SharedRole::Automatic,
        reception: ReceptionCheck::Standard,
        delivery: ControllerDelivery::HostManaged,
        driver_rate: false,
        wake_recovery: false,
        series_wake_replies: false,
        xbox_one_recovery: false,
        fixed_stereo: [false; 2],
        split_stereo: false,
        stereo_18_5ghz: false,
        stereo_36_5ghz: false,
        stereo_txq_5ghz: false,
        prepare_first_pairing: false,
        retry_missed_pairing: false,
        feedback: Feedback::MonitorOnly,
        monitor: MonitorLayout::Reference,
        diagnostics: false,
        prioritize_input: false,
    };

    pub const CARD: Self = Self {
        adapt: Permissions::CARD,
        lower_idle_station: true,
        wake_hint: WakeHint::Unknown,
        shared_role: SharedRole::Automatic,
        reception: ReceptionCheck::Standard,
        delivery: ControllerDelivery::HostManaged,
        driver_rate: false,
        wake_recovery: true,
        series_wake_replies: false,
        xbox_one_recovery: false,
        fixed_stereo: [false; 2],
        split_stereo: false,
        stereo_18_5ghz: false,
        stereo_36_5ghz: false,
        stereo_txq_5ghz: false,
        prepare_first_pairing: false,
        retry_missed_pairing: false,
        feedback: Feedback::TryNl80211,
        monitor: MonitorLayout::Extended,
        diagnostics: true,
        prioritize_input: true,
    };
}

// Driver binding is authoritative. A USB or PCI vendor ID alone cannot
// establish how the active Linux driver handles a controller.
type CardRule = fn(&Device, TxCapabilities) -> Option<RadioPolicy>;
const CARD_RULES: &[CardRule] = &[intel::policy, mediatek::policy, qualcomm::policy];

impl Device {
    pub fn monitor_tx_warning(&self) -> Option<&'static str> {
        // Upstream brcmf_net_mon_start_xmit frees the frame and returns
        // NETDEV_TX_OK. Monitor RX support tells us nothing about this.
        (self.driver.as_deref() == Some("brcmfmac")).then_some(
            "Upstream brcmfmac discards monitor transmissions, including Xbox controller commands",
        )
    }

    pub fn card_policy(&self, tx: TxCapabilities) -> RadioPolicy {
        CARD_RULES
            .iter()
            .find_map(|rule| rule(self, tx))
            .unwrap_or(RadioPolicy::CARD)
    }

    // USB discovery has already verified the receiver identity. A failed
    // binding check must abort discovery, even for a supported card driver.
    pub fn receiver_policy(&self, ifindex: u32, expected: u32) -> std::io::Result<RadioPolicy> {
        if ifindex != expected || self.driver.as_deref() != Some(mediatek::RECEIVER_DRIVER) {
            return Err(std::io::Error::other(
                "Xbox adapter interface changed during discovery",
            ));
        }
        Ok(self.receiver_defaults())
    }

    pub fn receiver_defaults(&self) -> RadioPolicy {
        // Ordinary USB cards can also bind mt76x2u. Keep unknown devices
        // and the original receiver on their measured reference path.
        if self.driver.as_deref() == Some(mediatek::RECEIVER_DRIVER)
            && self.bus == Some(Bus::Usb)
            && self.vendor.as_deref() == Some("045e")
            && self.product.as_deref() == Some("02fe")
        {
            RadioPolicy {
                monitor: MonitorLayout::SlimReceiver,
                ..RadioPolicy::REFERENCE
            }
        } else {
            RadioPolicy::REFERENCE
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
