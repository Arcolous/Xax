// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! The mt7921e driver spans multiple chips. Its wake hint applies to
//! the family, while the shared-AP restrictions require exact device IDs.
use super::{Device, RadioPolicy, ReceptionCheck, SharedRole, TxCapabilities, WakeHint};
#[cfg(test)]
use std::fs;
#[cfg(all(test, xax_wake_lab))]
use std::path::Path;

pub(super) const RECEIVER_DRIVER: &str = "mt76x2u";
const MT7921E: &str = "mt7921e";
const MT7922_PRODUCTS: [&str; 2] = ["0616", "7922"];

pub(super) fn policy(device: &Device, tx: TxCapabilities) -> Option<RadioPolicy> {
    if device.driver.as_deref() != Some(MT7921E) {
        return None;
    }
    // A conventional AP alongside the station can stall reception even
    // with no controller traffic. Preserve measured monitor timing too.
    // The three PCI IDs using MT7922 firmware share the unicast rate
    // limitation. Keep the sharing restrictions specific to 14c3.
    let base = match device.pci_id() {
        Some(("14c3", id)) if MT7922_PRODUCTS.contains(&id) => RadioPolicy {
            shared_role: SharedRole::RequireGroupOwner("MT7922"),
            reception: ReceptionCheck::BeforeSharing("MT7922"),
            wake_recovery: true,
            series_wake_replies: true,
            xbox_one_recovery: id == "0616",
            fixed_stereo: tx.stereo_rates,
            stereo_18_5ghz: tx.stereo_rates[1] && tx.stereo_18_5ghz,
            stereo_36_5ghz: tx.stereo_rates[1] && tx.stereo_36_5ghz,
            // Only this device was measured with the shared GO voice queue.
            stereo_txq_5ghz: id == "0616"
                && tx.stereo_rates[1]
                && tx.stereo_36_5ghz
                && tx.stereo_54_5ghz,
            ..RadioPolicy::REFERENCE
        },
        Some(("0b48", "7922")) => RadioPolicy {
            // Keep this variant's existing host rate comparison and
            // Identify retries, without a new pre-Hello delivery change.
            adapt: super::Permissions {
                pre_hello_recovery: false,
                ..super::Permissions::CARD
            },
            fixed_stereo: tx.stereo_rates,
            ..RadioPolicy::CARD
        },
        _ => RadioPolicy::CARD,
    };
    Some(RadioPolicy {
        wake_hint: WakeHint::NoKnownTrigger,
        ..base
    })
}

#[cfg(all(test, xax_wake_lab))]
pub(in crate::session::wifi) fn require_mt7922(device: &Path) -> std::io::Result<()> {
    // The dedicated wake experiment also admits 0B48:7922. Its stereo
    // capability does not change shared-mode or monitor layout policy.
    if !fs::read_link(device.join("driver"))?.ends_with(MT7921E)
        || !fs::read_to_string(device.join("uevent"))?
            .lines()
            .any(|line| {
                line == "PCI_ID=0B48:7922"
                    || line
                        .strip_prefix("PCI_ID=14C3:")
                        .is_some_and(|id| MT7922_PRODUCTS.contains(&id))
            })
    {
        return Err(std::io::Error::other(
            "this trial requires an MT7922 on mt7921e",
        ));
    }
    Ok(())
}

// Some mt76 drivers expose their software receive queues. If already
// accessible, report numeric queue, queued, head and tail only.
#[cfg(test)]
pub(in crate::session::wifi) fn queues(phy: u32) -> String {
    let file = format!("/sys/kernel/debug/ieee80211/phy{phy}/mt76/rx-queues");
    let Ok(rows) = fs::read_to_string(file) else {
        return String::new();
    };
    queue_summary(&rows)
}

#[cfg(test)]
fn queue_summary(rows: &str) -> String {
    let mut summary = String::new();
    for row in rows.lines().take(10) {
        let mut fields = row.split('|').map(|v| v.trim().parse::<u32>());
        if let [Some(Ok(q)), Some(Ok(n)), Some(Ok(head)), Some(Ok(tail))] =
            std::array::from_fn(|_| fields.next())
        {
            summary.push_str(&format!(" q{q}={n}/{head}/{tail}"));
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::wifi::hardware::{Bus, ControllerDelivery, Feedback, MonitorLayout};
    use std::io;

    #[test]
    fn mt7922_guard_matches_only_the_affected_pci_devices() -> io::Result<()> {
        let path = nix::unistd::mkdtemp("/tmp/xax-card-XXXXXX")?;
        std::os::unix::fs::symlink("../../drivers/mt7921e", path.join("driver"))?;
        for (vendor, card, guarded) in [
            ("0x14c3", "0x0616", true),
            ("0x14c3", "0x7922", true),
            ("0x14c3", "0x7961", false),
            ("0x1234", "0x0616", false),
            ("0x0b48", "0x7922", false),
            ("0x0b48", "0x0616", false),
            ("0x14c3", "0616", false),
            ("0x14c3", "0x0616-extra", false),
        ] {
            fs::write(path.join("vendor"), format!("{vendor}\n"))?;
            fs::write(path.join("device"), format!("{card}\n"))?;
            let device = Device::read(&path);
            assert_eq!(
                device.card_policy(TxCapabilities::default()).fixed_stereo,
                [false; 2]
            );
            let policy = device.card_policy(TxCapabilities {
                stereo_rates: [false, true],
                stereo_18_5ghz: true,
                stereo_36_5ghz: true,
                stereo_54_5ghz: true,
                ..TxCapabilities::default()
            });
            assert_eq!(policy.stereo_18_5ghz, guarded);
            assert_eq!(policy.stereo_36_5ghz, guarded);
            assert_eq!(policy.stereo_txq_5ghz, guarded && card == "0x0616");
            assert!(
                !device
                    .card_policy(TxCapabilities::default())
                    .stereo_txq_5ghz
            );
            assert_eq!(
                policy.fixed_stereo,
                [false, guarded || (vendor, card) == ("0x0b48", "0x7922")]
            );
            assert_eq!(
                policy.shared_role == SharedRole::RequireGroupOwner("MT7922"),
                guarded
            );
            assert_eq!(
                policy.reception == ReceptionCheck::BeforeSharing("MT7922"),
                guarded
            );
            assert!(policy.wake_recovery);
            assert_eq!(policy.series_wake_replies, guarded);
            assert_eq!(policy.xbox_one_recovery, guarded && card == "0x0616");
            assert_eq!(policy.delivery, ControllerDelivery::HostManaged);
            assert_eq!(
                policy.monitor,
                if guarded {
                    MonitorLayout::Reference
                } else {
                    MonitorLayout::Extended
                }
            );
        }
        fs::remove_dir_all(path)
    }

    #[test]
    fn only_the_matching_driver_and_ids_select_the_mt7922_policy() {
        for driver in [None, Some("other"), Some("mt7921e")] {
            let mut device = Device {
                driver: driver.map(str::to_owned),
                bus: Some(Bus::Pci),
                vendor: Some("0x14c3".into()),
                product: None,
            };
            assert_eq!(
                device.card_policy(TxCapabilities::default()).shared_role,
                SharedRole::Automatic
            );
            device.product = Some("0x0616".into());
            if driver == Some("mt7921e") {
                let policy = device.card_policy(TxCapabilities::default());
                assert_eq!(policy.feedback, Feedback::MonitorOnly);
                assert!(!policy.diagnostics && !policy.prioritize_input);
            } else {
                assert_eq!(
                    device.card_policy(TxCapabilities::default()).shared_role,
                    SharedRole::Automatic
                );
            }
        }
    }

    #[test]
    fn queue_summaries_only_report_complete_numeric_rows() {
        let input = " queue | hw-queued | head | tail |\n 0 | 1535 | 22 | 23 |\n 1 | 24 | 3 |\n 2 | 127 | 12 | 13 |\n";
        assert_eq!(queue_summary(input), " q0=1535/22/23 q2=127/12/13");
        assert!(queue_summary("unavailable").is_empty());
    }
}
