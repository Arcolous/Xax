// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Evaluate the roles Xax puts on one channel against nl80211 limits.
use super::*;

pub(super) const WIPHY_RADIOS: u16 = 331;
pub(super) const WIPHY_INTERFACE_COMBINATIONS: u16 = 332;
pub(super) const VIF_RADIO_MASK: u16 = 333;
pub(super) const RADIO_INDEX: u16 = 1;
pub(super) const RADIO_FREQ_RANGE: u16 = 2;
pub(super) const RADIO_INTERFACE_COMBINATION: u16 = 3;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Sharing {
    Unsupported,
    MatchBeacon,
    Supported,
}

#[derive(Clone, Copy)]
pub(super) struct Radio<'a> {
    pub data: &'a [u8],
    pub station: &'a [u8],
    pub channels: &'a [u8],
}

// Missing and zero both allow every radio. Conflicting or truncated
// attributes cannot establish permission or a change in eligibility.
pub(super) fn radio_mask(station: &[u8]) -> Option<u32> {
    match netlink::fields(station, [VIF_RADIO_MASK])? {
        [None] => Some(0),
        [Some(bytes)] => Some(u32::from_ne_bytes(bytes.try_into().ok()?)),
    }
}

impl<'a> Radio<'a> {
    pub fn multi(self) -> bool {
        attributes(self.data)
            .any(|(kind, _)| matches!(kind, WIPHY_RADIOS | WIPHY_INTERFACE_COMBINATIONS))
    }

    pub fn advertises(self, role: u32) -> bool {
        values(self.data, SUPPORTED).any(|types| get(types, role as u16).is_some())
    }

    // A shared station may be restricted to a subset of the physical radios.
    // The mask is an allowance, not evidence of where a link is active.
    fn allows(self, index: u32) -> bool {
        radio_mask(self.station).is_some_and(|mask| mask == 0 || mask & (1 << index) != 0)
    }

    fn limits(self, mode: Mode, role: u32, contexts: u32, radio: Option<&[u8]>) -> Sharing {
        // Software interface types do not consume hardware slots.
        let required = [
            Some(role),
            Some(MONITOR),
            mode.is_shared().then_some(STATION),
        ]
        .map(|role| {
            role.map(|t| t as u16)
                .filter(|&t| !values(self.data, SOFTWARE).any(|types| get(types, t).is_some()))
        });
        let combined = |kind| {
            let entries = values(self.data, kind)
                .flat_map(attributes)
                .map(|(_, entry)| entry);
            combinations(entries, required, contexts)
        };
        match radio {
            None => combined(COMBINATIONS),
            // Per-radio combinations are repeated attributes, not an indexed list.
            Some(local) => combinations(
                values(local, RADIO_INTERFACE_COMBINATION),
                required,
                contexts,
            )
            .min(combined(WIPHY_INTERFACE_COMBINATIONS)),
        }
    }

    fn on_channel(self, mode: Mode, role: u32, contexts: u32, channel: u8) -> Sharing {
        // With WIPHY_RADIOS the ordinary list describes radio zero only.
        // A combination must fit both the whole wiphy and the radio serving
        // this primary frequency. Never pool slots across radios.
        let khz = frequency(channel) * 1000;
        let in_range = |range: &[u8]| {
            // NL80211_WIPHY_RADIO_FREQ_ATTR_START and END are in kHz.
            let (Some(start), Some(end)) = (number(range, 1), number(range, 2)) else {
                return false;
            };
            (start..end).contains(&khz)
        };
        let mut radios = values(self.data, WIPHY_RADIOS)
            .flat_map(attributes)
            .filter(|(_, radio)| values(radio, RADIO_FREQ_RANGE).any(in_range));
        let Some((index, radio)) = radios.next() else {
            return Sharing::Unsupported;
        };
        if radios.next().is_some()
            || index >= 32
            || number(radio, RADIO_INDEX) != Some(u32::from(index))
            || (mode.is_shared() && !self.allows(u32::from(index)))
        {
            return Sharing::Unsupported;
        }
        self.limits(mode, role, contexts, Some(radio))
    }

    // On a multi-radio device the selected band can change which roles
    // are supported. A 6 GHz share can only roam to 5 GHz destinations.
    fn candidates(self, mode: Mode) -> impl Iterator<Item = u8> + 'a {
        let current = station_link(self.station).map(|link| number(link, FREQ));
        self.channels
            .iter()
            .copied()
            .filter(move |&channel| match (mode, &current) {
                (Mode::Share, Err(_)) => false,
                (Mode::Share, Ok(Some(5925..=7125))) => channel > 11,
                (Mode::Share, Ok(Some(mhz))) => frequency(channel) == *mhz,
                (Mode::Dedicated(Some(fixed)), _) => channel == fixed,
                _ => true,
            })
    }

    pub fn support(self, mode: Mode, role: u32, contexts: u32) -> Sharing {
        if !self.multi() {
            return self.limits(mode, role, contexts, None);
        }
        self.candidates(mode)
            .map(|ch| self.on_channel(mode, role, contexts, ch))
            .max()
            .unwrap_or(Sharing::Unsupported)
    }

    pub fn available(self, mode: Mode, role: u32) -> Vec<u8> {
        if !self.multi() {
            return self.channels.to_vec();
        }
        self.candidates(mode)
            .filter(|&ch| self.on_channel(mode, role, 1, ch) != Sharing::Unsupported)
            .collect()
    }

    // Do not trade away AP channels for a second context advertised on
    // another band. A connected station already fixes the candidate band.
    pub fn prefers_go(self, mode: Mode) -> bool {
        self.support(mode, AP, 2) == Sharing::Unsupported
            && self.support(mode, P2P_GO, 2) == Sharing::Supported
            && (!self.multi()
                || self.candidates(mode).all(|ch| {
                    self.on_channel(mode, AP, 1, ch) == Sharing::Unsupported
                        || self.on_channel(mode, P2P_GO, 2, ch) == Sharing::Supported
                }))
    }

    // The station watch survives a disconnect. Include every channel
    // reachable during independent operation, even if we start connected.
    pub fn concurrent(self, role: u32) -> bool {
        if !self.multi() {
            return self.support(Mode::Independent, role, 2) == Sharing::Supported;
        }
        let available = self.available(Mode::Independent, role);
        !available.is_empty()
            && available
                .into_iter()
                .all(|ch| self.on_channel(Mode::Independent, role, 2, ch) == Sharing::Supported)
    }

    pub fn handoff(self, role: u32, sharing: SharedRole) -> nm::Handoff {
        if !self.concurrent(role) {
            return nm::Handoff::Release;
        }
        // Only a GO can use separate channels. A multi-radio dump does not prove
        // the two channels can be used together, and the MT7922 needs
        // both roles on one channel even with two advertised contexts.
        if role == P2P_GO && !self.multi() && sharing == SharedRole::Automatic {
            nm::Handoff::Separate(self.channels.to_vec())
        } else {
            nm::Handoff::SameChannel
        }
    }
}

// Limits in a single combination apply together. Distinct combinations
// are alternatives, even when they arrived in different dump messages.
fn combinations<'a>(
    entries: impl Iterator<Item = &'a [u8]>,
    required: [Option<u16>; 3],
    channels: u32,
) -> Sharing {
    let hardware = required.into_iter().flatten();
    let count = hardware.clone().count() as u32;
    if count <= 1 && channels == 1 {
        return Sharing::Supported;
    }
    let mut support = Sharing::Unsupported;
    'combos: for combo in entries {
        // NL80211_IFACE_COMB_MAXNUM and NUM_CHANNELS
        if number(combo, 2).unwrap_or(0) < count || number(combo, 4).unwrap_or(0) < channels {
            continue;
        }
        let mut covered = [false; 3];
        for (_, limit) in attributes(get(combo, 1).unwrap_or_default()) {
            // NL80211_IFACE_LIMIT_TYPES and MAX
            let types = get(limit, 2).unwrap_or_default();
            let mut used = 0;
            for (i, t) in hardware.clone().enumerate() {
                if get(types, t).is_some() {
                    covered[i] = true;
                    used += 1;
                }
            }
            if used > number(limit, 1).unwrap_or(0) {
                continue 'combos;
            }
        }
        if covered[..count as usize].iter().all(|&v| v) {
            // NL80211_IFACE_COMB_STA_AP_BI_MATCH. A different valid
            // combination can still allow independent beacon intervals.
            if get(combo, 3).is_none() {
                return Sharing::Supported;
            }
            support = Sharing::MatchBeacon;
        }
    }
    support
}
#[cfg(test)]
mod tests {
    use super::super::tests::{combination, radio};
    use super::*;

    const LOW: (u32, u32) = (2_400_000, 2_500_000);
    const HIGH: (u32, u32) = (5_150_000, 5_895_000);

    fn add_radio(phy: &mut Attributes, index: u16, ranges: &[(u32, u32)], combos: &[&Attributes]) {
        let mut radio = Attributes::default();
        radio.number(1, index.into());
        for &(start, end) in ranges {
            let mut range = Attributes::default();
            range.number(1, start);
            range.number(2, end);
            radio.put(2 | 0x8000, range.bytes());
        }
        for combo in combos {
            radio.put(3 | 0x8000, combo.bytes());
        }
        let mut list = Attributes::default();
        list.put(index | 0x8000, radio.bytes());
        phy.put(WIPHY_RADIOS | 0x8000, list.bytes());
    }

    fn global(phy: &mut Attributes, combo: &Attributes) {
        let mut list = Attributes::default();
        list.put(1, combo.bytes());
        phy.put(WIPHY_INTERFACE_COMBINATIONS | 0x8000, list.bytes());
    }

    fn card<'a>(phy: &'a Attributes, station: &'a Attributes) -> Radio<'a> {
        Radio {
            data: phy.bytes(),
            station: station.bytes(),
            channels: &[36, 1, 6, 161],
        }
    }

    #[test]
    fn each_band_needs_its_own_complete_combination_and_global_capacity() {
        let shared = combination(&[(1, &[STATION]), (1, &[AP])], 2, 2);
        let single = combination(&[(1, &[STATION, AP])], 1, 1);
        let mut phy = radio(&[&single], true);
        add_radio(&mut phy, 0, &[LOW], &[&single]);
        add_radio(&mut phy, 1, &[HIGH], &[&single, &shared]);
        let idle = Attributes::default();
        let available = |phy: &Attributes| card(phy, &idle).available(Mode::Independent, AP);
        assert!(available(&phy).is_empty());
        global(&mut phy, &single);
        assert!(available(&phy).is_empty());
        global(&mut phy, &shared);
        assert_eq!(available(&phy), [36, 161]);
        let view = card(&phy, &idle);
        assert!(view.concurrent(AP));
        assert_eq!(view.available(Mode::Dedicated(None), AP), view.channels);
        assert_eq!(view.available(Mode::Dedicated(Some(6)), AP), [6]);

        let mut low = Attributes::default();
        low.number(FREQ, 2412);
        assert_eq!(
            card(&phy, &low).support(Mode::Share, AP, 1),
            Sharing::Unsupported
        );
        // A permissive first-radio list cannot qualify another band.
        let mut phy = radio(&[&shared], true);
        add_radio(&mut phy, 0, &[LOW], &[&shared]);
        add_radio(&mut phy, 1, &[HIGH], &[&single]);
        global(&mut phy, &shared);
        assert_eq!(available(&phy), [1, 6]);
        assert_eq!(card(&phy, &low).available(Mode::Share, AP), [1]);
        let mut six = Attributes::default();
        six.number(FREQ, 5955);
        assert_eq!(
            card(&phy, &six).support(Mode::Share, AP, 1),
            Sharing::Unsupported
        );
    }

    #[test]
    fn roam_resolves_the_role_for_each_destination_radio_from_either_band() {
        use super::super::capabilities::{ModeSupport, tests::advertise, tx_capabilities};
        use crate::session::wifi::hardware::tests::mt7922_card;
        let mut ap = combination(&[(2, &[STATION, AP])], 2, 1);
        ap.put(3, &[]);
        let go = combination(&[(2, &[STATION, P2P_GO])], 2, 2);
        let mut phy = advertise(radio(&[&ap], true), &[STATION, AP, P2P_GO, MONITOR], None);
        global(&mut phy, &ap);
        global(&mut phy, &go);
        add_radio(&mut phy, 0, &[(5_150_000, 5_350_000)], &[&ap]);
        add_radio(&mut phy, 1, &[(5_735_000, 5_895_000)], &[&go]);
        let mut station = Attributes::default();
        station.number(FREQ, 6135);
        let sharing = mt7922_card()
            .card_policy(tx_capabilities(phy.bytes()))
            .shared_role;
        let choices = ModeSupport::roam_channels(card(&phy, &station), SharedRole::Automatic);
        assert_eq!(
            choices,
            [
                roam::Channel {
                    channel: 36,
                    role: AP,
                    independent: None
                },
                roam::Channel {
                    channel: 161,
                    role: P2P_GO,
                    independent: Some(P2P_GO)
                },
            ]
        );
        assert_eq!(
            ModeSupport::roam_channels(card(&phy, &station), sharing),
            choices[1..]
        );
        let mut low = Attributes::default();
        low.number(FREQ, 2437);
        assert_eq!(
            ModeSupport::roam_channels(card(&phy, &low), SharedRole::Automatic),
            choices
        );
        station.number(VIF_RADIO_MASK, 1);
        assert_eq!(
            ModeSupport::roam_channels(card(&phy, &station), SharedRole::Automatic),
            choices[..1]
        );
        assert!(ModeSupport::roam_channels(card(&phy, &station), sharing).is_empty());
    }

    #[test]
    fn only_an_eligible_two_context_go_can_keep_a_different_live_channel() {
        use nm::Handoff;
        let station = Attributes::default();
        let ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let go = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 2);
        let mut phy = radio(&[&ap, &go], true);
        let intel = card(&phy, &station);
        let handoff = intel.handoff(P2P_GO, SharedRole::Automatic);
        assert!(handoff.allows(36, 6));
        assert!(handoff.allows(36, 161));
        assert!(!handoff.allows(36, 44));
        assert!(!handoff.allows(44, 6));
        assert_eq!(intel.handoff(AP, SharedRole::Automatic), Handoff::Release);
        assert_eq!(
            intel.handoff(P2P_GO, SharedRole::RequireGroupOwner("MT7922")),
            Handoff::SameChannel
        );
        global(&mut phy, &go);
        add_radio(&mut phy, 0, &[LOW], &[&go]);
        add_radio(&mut phy, 1, &[HIGH], &[&go]);
        assert_eq!(
            card(&phy, &station).handoff(P2P_GO, SharedRole::Automatic),
            Handoff::SameChannel
        );
    }

    #[test]
    fn a_dual_context_go_on_one_band_cannot_displace_ap_on_another() {
        let ap = combination(&[(2, &[STATION, AP])], 2, 1);
        let go = combination(&[(2, &[STATION, P2P_GO])], 2, 2);
        let mut phy = radio(&[&ap], true);
        global(&mut phy, &ap);
        global(&mut phy, &go);
        // A partial dump with only the combined list cannot use radio zero.
        let idle = Attributes::default();
        assert_eq!(
            card(&phy, &idle).support(Mode::Independent, AP, 1),
            Sharing::Unsupported
        );
        add_radio(&mut phy, 0, &[LOW], &[&ap]);
        add_radio(&mut phy, 1, &[HIGH], &[&ap, &go]);
        assert!(!card(&phy, &idle).prefers_go(Mode::Independent));
        for (mhz, prefer) in [(2412, false), (5180, true), (5955, true)] {
            let mut station = Attributes::default();
            station.number(FREQ, mhz);
            assert_eq!(card(&phy, &station).prefers_go(Mode::Share), prefer);
        }
    }

    #[test]
    fn station_mask_and_ranges_constrain_shared_channels_only() {
        let combo = combination(&[(2, &[STATION, AP])], 2, 1);
        let mut phy = radio(&[], true);
        add_radio(&mut phy, 0, &[LOW], &[&combo]);
        add_radio(
            &mut phy,
            1,
            &[(5_180_000, 5_200_000), (5_800_000, 5_805_000)],
            &[&combo],
        );
        global(&mut phy, &combo);
        for (mask, channels) in [(0, &[36, 1, 6][..]), (1, &[1, 6]), (2, &[36]), (4, &[])] {
            let mut station = Attributes::default();
            station.number(VIF_RADIO_MASK, mask);
            let view = card(&phy, &station);
            assert_eq!(view.available(Mode::Share, AP), channels);
            assert_eq!(view.available(Mode::Dedicated(None), AP), [36, 1, 6]);
            station.number(VIF_RADIO_MASK, 0);
            assert!(card(&phy, &station).available(Mode::Share, AP).is_empty());
        }
        let mut malformed = Attributes::default();
        malformed.put(VIF_RADIO_MASK, &[0]);
        assert!(card(&phy, &malformed).available(Mode::Share, AP).is_empty());
        add_radio(&mut phy, 2, &[LOW], &[&combo]);
        assert_eq!(
            card(&phy, &Attributes::default()).available(Mode::Independent, AP),
            [36]
        );
    }

    #[test]
    fn report_applies_each_radios_beacon_limit_and_station_mask() {
        use super::super::{capabilities::tests::advertise, report};
        use serde_json::json;

        let shared = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let mut matching = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        matching.put(3, &[]);
        let mut phy = advertise(radio(&[], true), &[STATION, AP, MONITOR], None);
        global(&mut phy, &shared);
        add_radio(&mut phy, 0, &[LOW], &[&matching]);
        add_radio(&mut phy, 1, &[HIGH], &[&shared]);
        let mut station = Attributes::default();
        station.number(FREQ, 2412);
        let snapshot =
            |station: &Attributes| report::build(card(&phy, station), Path::new("/nonexistent"));
        let all = snapshot(&station);
        assert_eq!(all["multiple_radios"], true);
        assert_eq!(all["shared_ap"]["channels"], json!([1, 6, 36, 161]));
        assert_eq!(all["shared_ap"]["requires_matching_beacon"], json!([1, 6]));
        assert_eq!(
            all["shared_go"]["unavailable"],
            "missing Wi-Fi Direct group owner"
        );
        station.number(VIF_RADIO_MASK, 2);
        let high = snapshot(&station);
        assert_eq!(high["shared_ap"]["channels"], json!([36, 161]));
        assert_eq!(high["shared_ap"]["requires_matching_beacon"], json!([]));
        assert_eq!(high["dedicated_ap"]["channels"], json!([1, 6, 36, 161]));
    }

    #[test]
    fn both_levels_constrain_beacons_monitor_slots_and_channel_contexts() {
        let dual = combination(&[(2, &[AP, STATION])], 2, 2);
        let mut matching = combination(&[(2, &[AP, STATION])], 2, 1);
        matching.put(3, &[]);
        let idle = Attributes::default();
        for (local, combined) in [(&dual, &matching), (&matching, &dual)] {
            let mut phy = radio(&[&dual], true);
            global(&mut phy, combined);
            add_radio(&mut phy, 0, &[LOW], &[local]);
            add_radio(&mut phy, 1, &[HIGH], &[&dual]);
            let view = card(&phy, &idle);
            assert!(!view.concurrent(AP));
            let mut station = Attributes::default();
            station.number(FREQ, 2412);
            let shared = card(&phy, &station).support(Mode::Share, AP, 1);
            assert_eq!(shared, Sharing::MatchBeacon);
            assert!(shared.check(station.bytes(), || Some(102)).is_err());
        }
        let mut hardware_monitor = radio(&[], false);
        global(&mut hardware_monitor, &dual);
        add_radio(&mut hardware_monitor, 0, &[LOW, HIGH], &[&dual]);
        assert_eq!(
            card(&hardware_monitor, &idle).support(Mode::Independent, AP, 1),
            Sharing::Unsupported
        );
    }

    #[test]
    fn sharing_checks_the_destination_before_rejecting_the_current_band() {
        use super::super::capabilities::{ModeSupport, tests::advertise};
        let single = combination(&[(1, &[STATION, AP])], 1, 1);
        let shared = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let mut phy = advertise(radio(&[&single], true), &[STATION, AP, MONITOR], None);
        global(&mut phy, &shared);
        add_radio(&mut phy, 0, &[LOW], &[&single]);
        add_radio(&mut phy, 1, &[HIGH], &[&shared]);
        for mhz in [2437, 2422] {
            let mut station = Attributes::default();
            station.number(FREQ, mhz);
            let view = card(&phy, &station);
            let gates = ModeSupport::for_policy(view, Mode::Share, RadioPolicy::CARD);
            assert_eq!(gates.combination, Sharing::Unsupported);
            assert!(gates.check().is_err());
            let super::super::capabilities::SharedStart::Roam(candidates) = gates
                .shared_start(view, RadioPolicy::CARD, mhz, || None)
                .unwrap()
            else {
                panic!("expected a 5 GHz destination")
            };
            assert!(
                gates
                    .shared_start(view, RadioPolicy::REFERENCE, mhz, || None)
                    .is_err()
            );
            assert_eq!(
                candidates.iter().map(|c| c.channel).collect::<Vec<_>>(),
                [36, 161]
            );
            station.number(VIF_RADIO_MASK, 1);
            let masked = card(&phy, &station);
            assert!(
                ModeSupport::for_policy(masked, Mode::Share, RadioPolicy::CARD)
                    .shared_start(masked, RadioPolicy::CARD, mhz, || None)
                    .is_err()
            );
            assert!(
                ModeSupport::roam_channels(card(&phy, &station), SharedRole::Automatic).is_empty()
            );
        }
    }

    #[test]
    fn disconnected_start_chooses_only_the_role_supporting_the_preferred_channel() {
        use super::super::capabilities::{ModeSupport, tests::advertise};
        let ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let go = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 2);
        let mut phy = advertise(radio(&[&ap], true), &[STATION, AP, P2P_GO, MONITOR], None);
        global(&mut phy, &ap);
        global(&mut phy, &go);
        add_radio(&mut phy, 0, &[LOW], &[&ap]);
        add_radio(&mut phy, 1, &[HIGH], &[&go]);
        let station = Attributes::default();
        let view = card(&phy, &station);
        let chosen = ModeSupport::for_policy(view, Mode::Independent, RadioPolicy::CARD);
        assert_eq!(chosen.role, AP);
        assert_eq!(view.available(Mode::Independent, chosen.role), [1, 6]);
        assert_eq!(view.available(Mode::Independent, P2P_GO), [36, 161]);
        let alternative = |scan: &[u8]| {
            super::super::plan::IndependentRole::other(view, RadioPolicy::CARD, chosen.role, scan)
                .unwrap()
        };
        for (hint, role, expected) in [
            (Some(161), Some(P2P_GO), vec![161, 36]),
            (Some(6), None, vec![6, 1]),
            (None, None, vec![1, 6]),
        ] {
            let mut scan = view.available(Mode::Independent, chosen.role);
            let other = alternative(&scan);
            assert_eq!(other.choose(&mut scan, hint).map(|(role, _)| role), role);
            Mode::Independent.prefer_saved(&mut scan, hint);
            assert_eq!(scan, expected);
        }
        for (failed_go, channel, role, expected) in [
            (true, 161, None, vec![1, 6]),
            (false, 6, Some(P2P_GO), vec![36, 161]),
        ] {
            let mut scan = view.available(Mode::Independent, chosen.role);
            let retry = alternative(&scan).after_refusal(&mut scan, failed_go, channel);
            assert_eq!(retry.unwrap().map(|(r, _)| r), role);
            assert_eq!(scan, expected);
        }
        let mut scan = view.available(Mode::Independent, chosen.role);
        assert!(
            alternative(&scan)
                .after_refusal(&mut scan, true, 149)
                .is_err()
        );
    }

    #[test]
    fn beacon_mismatch_can_seek_five_ghz_but_never_relaxes_width_or_five_ghz_rules() {
        use super::super::capabilities::{ModeSupport, SharedStart, tests::advertise};
        let mut shared = combination(&[(2, &[STATION, AP])], 2, 1);
        shared.put(3, &[]);
        let phy = advertise(radio(&[&shared], true), &[STATION, AP, MONITOR], None);
        let start = |mhz, tu, width| {
            let mut station = Attributes::default();
            station.number(FREQ, mhz);
            station.number(WIDTH, width);
            let view = card(&phy, &station);
            ModeSupport::for_policy(view, Mode::Share, RadioPolicy::CARD).shared_start(
                view,
                RadioPolicy::CARD,
                mhz,
                || Some(tu),
            )
        };
        assert_eq!(start(2437, 100, 1).unwrap(), SharedStart::Current(AP));
        let SharedStart::Roam(choices) = start(2437, 200, 1).unwrap() else {
            panic!("expected a roam")
        };
        assert!(
            choices
                .iter()
                .all(|c| c.channel >= 36 && c.independent.is_none())
        );
        assert!(start(2437, 200, 6).is_err());
        assert!(start(5180, 200, 1).is_err());
    }
}
