//! iwlwifi tracks the power-management bit even on injected traffic.
//! Install stations and let controller polls release buffered commands
//! at driver-selected rates only when the AP advertises both operations.
use super::{ControllerDelivery, Device, RadioPolicy, TxCapabilities};

pub(super) fn policy(device: &Device, tx: TxCapabilities) -> Option<RadioPolicy> {
    if device.driver.as_deref() != Some("iwlwifi") {
        return None;
    }
    let mut policy = RadioPolicy::CARD;
    if tx.new_station && tx.ap_uapsd {
        policy.delivery = ControllerDelivery::DriverUapsd;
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
                            ..RadioPolicy::CARD
                        }
                    );
                }
            }
        }
    }
}
