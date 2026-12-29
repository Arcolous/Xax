// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Intel cards can use driver-selected rates independently of who
//! answers controller polls on the Xbox AP.
use super::{Bus, ControllerDelivery, Device, RadioPolicy, TxCapabilities};

pub(super) fn policy(device: &Device, tx: TxCapabilities) -> Option<RadioPolicy> {
    if device.driver.as_deref() != Some("iwlwifi") {
        return None;
    }
    let mut policy = RadioPolicy::CARD;
    if device.bus == Some(Bus::Pci) && device.pci_id() == Some(("8086", "43f0")) {
        // Switching delivery after association was too late on this card.
        // Answer from the first poll, keeping the working driver rates.
        policy.adapt = super::Permissions::PINNED;
        policy.driver_rate = true;
        policy.lower_idle_station = false;
        // The first sync can be the only advance notice of the address.
        // The selected band must also support pairing::Support::Station.
        policy.prepare_first_pairing = tx.new_station;
        policy.retry_missed_pairing = true;
    } else if tx.can_use_uapsd() {
        policy.delivery = ControllerDelivery::DriverUapsd;
        policy.driver_rate = true;
        policy.lower_idle_station = false;
    }
    Some(policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iwlwifi_requires_both_operations_regardless_of_basic_rates() {
        let device = Device {
            driver: Some("iwlwifi".into()),
            ..Device::default()
        };
        for new_station in [false, true] {
            for ap_uapsd in [false, true] {
                for basic_rates in [[false, false], [true, false], [false, true], [true, true]] {
                    let tx = TxCapabilities {
                        new_station,
                        ap_uapsd,
                        basic_rates,
                        ..TxCapabilities::default()
                    };
                    let delivery = if new_station && ap_uapsd {
                        ControllerDelivery::DriverUapsd
                    } else {
                        ControllerDelivery::HostManaged
                    };
                    assert_eq!(
                        device.card_policy(tx),
                        RadioPolicy {
                            delivery,
                            driver_rate: new_station && ap_uapsd,
                            lower_idle_station: !(new_station && ap_uapsd),
                            ..RadioPolicy::CARD
                        }
                    );
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn only_the_observed_intel_pci_device_starts_with_host_replies_and_driver_rates() {
    use super::tests::{FULL_TX, intel_43f0, intel_card};
    for tx in [
        FULL_TX,
        TxCapabilities {
            ap_uapsd: false,
            ..FULL_TX
        },
        TxCapabilities::default(),
    ] {
        assert_eq!(
            intel_43f0().card_policy(tx),
            RadioPolicy {
                driver_rate: true,
                lower_idle_station: false,
                adapt: super::Permissions::PINNED,
                prepare_first_pairing: tx.new_station,
                retry_missed_pairing: true,
                ..RadioPolicy::CARD
            }
        );
    }
    for card in [
        intel_card(),
        Device {
            bus: Some(Bus::Usb),
            ..intel_43f0()
        },
        Device {
            bus: None,
            ..intel_43f0()
        },
        Device {
            vendor: Some("0x8087".into()),
            ..intel_43f0()
        },
        Device {
            product: None,
            ..intel_43f0()
        },
    ] {
        assert_eq!(
            card.card_policy(FULL_TX),
            RadioPolicy {
                delivery: ControllerDelivery::DriverUapsd,
                driver_rate: true,
                lower_idle_station: false,
                ..RadioPolicy::CARD
            }
        );
    }
    let other = Device {
        driver: Some("other".into()),
        ..intel_43f0()
    };
    assert_eq!(other.card_policy(FULL_TX), RadioPolicy::CARD);
}
