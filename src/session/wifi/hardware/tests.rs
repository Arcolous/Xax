// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Cross-vendor checks for the single entry point used by survey and report.
use super::*;

pub const FULL_TX: TxCapabilities = TxCapabilities {
    new_station: true,
    ap_uapsd: true,
    basic_rates: [true; 2],
    stereo_rates: [true; 2],
    stereo_18_5ghz: true,
    stereo_36_5ghz: true,
    stereo_54_5ghz: true,
};

// Feed the production selector in the controller and sharing simulations.
pub fn intel_card() -> Device {
    Device {
        product: Some("0x43f1".into()),
        ..intel_43f0()
    }
}

pub fn intel_43f0() -> Device {
    Device {
        driver: Some("iwlwifi".into()),
        bus: Some(Bus::Pci),
        vendor: Some("0x8086".into()),
        product: Some("0x43f0".into()),
    }
}

pub fn mt7922_card() -> Device {
    Device {
        driver: Some("mt7921e".into()),
        bus: Some(Bus::Pci),
        vendor: Some("0x14c3".into()),
        product: Some("0x0616".into()),
    }
}

pub fn receiver(product: &str) -> Device {
    Device {
        driver: Some("mt76x2u".into()),
        bus: Some(Bus::Usb),
        vendor: Some("045e".into()),
        product: Some(product.into()),
    }
}

#[test]
fn slim_monitor_requires_the_verified_receiver_and_usb_identity() {
    let mut slim = receiver("02fe");
    assert_eq!(
        slim.receiver_policy(42, 42).unwrap(),
        RadioPolicy {
            monitor: MonitorLayout::SlimReceiver,
            ..RadioPolicy::REFERENCE
        }
    );
    assert!(slim.receiver_policy(42, 43).is_err());
    assert_eq!(slim.card_policy(FULL_TX), RadioPolicy::CARD);
    for other in [
        receiver("02e6"),
        Device {
            vendor: Some("1234".into()),
            ..receiver("02fe")
        },
        Device {
            bus: None,
            ..receiver("02fe")
        },
    ] {
        assert_eq!(
            other.receiver_policy(42, 42).unwrap(),
            RadioPolicy::REFERENCE
        );
    }
    slim.driver = Some("mt7921e".into());
    assert!(slim.receiver_policy(42, 42).is_err());
}

#[test]
fn optional_tx_status_preserves_the_mt7922_and_receiver_paths() {
    let device = Device {
        driver: Some("mt76x2u".into()),
        bus: Some(Bus::Usb),
        ..Device::default()
    };
    let receiver = device.receiver_policy(42, 42).unwrap();
    assert_eq!(receiver, RadioPolicy::REFERENCE);
    assert!(device.receiver_policy(7, 42).is_err());
    // An ordinary USB computer card can have exactly the same driver.
    let card = device.card_policy(FULL_TX);
    assert_eq!(card.feedback, Feedback::TryNl80211);
    assert_eq!(card.monitor, MonitorLayout::Extended);
    assert_eq!(card.delivery, ControllerDelivery::HostManaged);
    assert!(card.diagnostics && card.prioritize_input);

    let device = mt7922_card();
    assert!(device.receiver_policy(42, 42).is_err());
    let mt7922 = device.card_policy(FULL_TX);
    assert_eq!(mt7922.feedback, receiver.feedback);
    assert_eq!(mt7922.monitor, receiver.monitor);
    assert_eq!(mt7922.delivery, receiver.delivery);
    assert!(!mt7922.diagnostics && !mt7922.prioritize_input);
}

#[test]
fn vendor_rules_are_disjoint_and_unknown_drivers_keep_card_behavior() {
    for (driver, matched) in [
        (Some("iwlwifi"), true),
        (Some("mt7921e"), true),
        (Some("ath10k_usb"), true),
        (Some("ath11k_ahb"), true),
        (Some("ath12k_pci"), true),
        (None, false),
        (Some(""), false),
        (Some("rtw89_8852ce"), false),
        (Some("iwlwifi_test"), false),
        (Some("mt7921eu"), false),
        (Some("ath12k_pci_extra"), false),
    ] {
        let device = Device {
            driver: driver.map(str::to_owned),
            bus: Some(Bus::Pci),
            vendor: Some("0x14c3".into()),
            product: Some("0x0616".into()),
        };
        for tx in [TxCapabilities::default(), FULL_TX] {
            assert_eq!(
                CARD_RULES
                    .iter()
                    .filter(|rule| rule(&device, tx).is_some())
                    .count(),
                usize::from(matched),
                "{driver:?}"
            );
            if !matched {
                assert_eq!(device.card_policy(tx), RadioPolicy::CARD);
            }
        }
        assert!(device.receiver_policy(42, 42).is_err());
    }
}

#[test]
fn association_hints_are_driver_specific() {
    for (driver, hint) in [
        ("ath10k_pci", WakeHint::AssociationEvents),
        ("ath11k_ahb", WakeHint::AssociationEvents),
        ("ath12k", WakeHint::AssociationEvents),
        ("ath12k_pci", WakeHint::AssociationEvents),
        ("mt7921e", WakeHint::NoKnownTrigger),
        ("new_wifi", WakeHint::Unknown),
        ("ath12k_other", WakeHint::Unknown),
        ("ath12k2", WakeHint::Unknown),
    ] {
        let device = Device {
            driver: Some(driver.into()),
            ..Device::default()
        };
        assert_eq!(
            device.card_policy(FULL_TX),
            RadioPolicy {
                wake_hint: hint,
                ..RadioPolicy::CARD
            }
        );
    }
}
