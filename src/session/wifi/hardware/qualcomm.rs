// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! No nl80211 capability advertises WOW_ASSOC_REQ_EVENT. The driver
//! family is a probe hint only. It cannot grant wake eligibility.
use super::{Device, RadioPolicy, TxCapabilities, WakeHint};

pub(super) fn policy(device: &Device, _: TxCapabilities) -> Option<RadioPolicy> {
    let driver = device.driver.as_deref()?;
    let (family, bus) = driver.split_once('_').unwrap_or((driver, ""));
    if !matches!(family, "ath10k" | "ath11k" | "ath12k")
        || !matches!(bus, "" | "pci" | "ahb" | "sdio" | "usb" | "snoc")
    {
        return None;
    }
    Some(RadioPolicy {
        wake_hint: WakeHint::AssociationEvents,
        ..RadioPolicy::CARD
    })
}
