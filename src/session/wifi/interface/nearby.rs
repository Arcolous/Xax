// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Estimate overlap from cached beacon and probe responses. A network can
//! transmit anywhere in its advertised width. This is a ranking hint only.
use super::{CHANNELS, frequency, get, number, values};

// NL80211_BSS_CHAN_WIDTH describes the control channel. The operating
// bandwidth is in the HT and VHT Operation elements of the BSS instead.
const BSS: u16 = 47;
const BSS_FREQUENCY: u16 = 2;
const BSS_INFORMATION_ELEMENTS: u16 = 6;
const BSS_SIGNAL_MBM: u16 = 7;
const BSS_SEEN_MS_AGO: u16 = 10;
const BSS_BEACON_IES: u16 = 11;
pub(in crate::session::wifi) const STRONG_AP: u16 = 8;

#[derive(Clone, Copy, Default)]
pub(in crate::session::wifi) struct Nearby {
    pub costs: [u16; CHANNELS.len()],
    // Highest advertised utilization among the overlapping networks.
    // A missing report is not evidence of an idle channel.
    pub utilization: [Option<u8>; CHANNELS.len()],
    // Optional driver counters for the startup scan only, in 1/255 units.
    pub airtime: [Option<u8>; CHANNELS.len()],
    // Sum signal weights for ranking, but only link channels that were
    // actually covered by the same strong, wide BSS.
    wide: [u16; CHANNELS.len()],
}

// The five-byte QBSS Load element reports channel utilization in
// 1/255 units after the two-byte station count. Ignore ambiguous data.
fn load(mut ies: &[u8]) -> Option<u8> {
    let mut value = None;
    while !ies.is_empty() {
        let (&[tag, len], tail) = ies.split_first_chunk()?;
        let (data, rest) = tail.split_at_checked(usize::from(len))?;
        ies = rest;
        if tag == 11 {
            if len != 5 || value.is_some() {
                return None;
            }
            value = Some(data[2]);
        }
    }
    value
}

impl Nearby {
    pub fn shares_wide(&self, first: u8, second: u8) -> bool {
        let index = |ch| CHANNELS.iter().position(|&c| c == ch);
        match (index(first), index(second)) {
            (Some(i), Some(j)) => self.wide[i] & (1 << j) != 0,
            _ => false,
        }
    }
}

struct Spectrum {
    center: u32,
    width: u32,
    other_80: Option<u32>,
}

impl Spectrum {
    // All frequencies and widths are in MHz. An Xbox channel is 20 MHz.
    fn overlap(&self, mhz: u32) -> u32 {
        let mut distance = self.center.abs_diff(mhz);
        if let Some(other) = self.other_80 {
            distance = distance.min(other.abs_diff(mhz));
        }
        (self.width / 2 + 10).saturating_sub(distance).min(20)
    }

    fn vht(primary: u32, width: u8, first: u8, second: u8) -> Option<Self> {
        // Both forms of 160 and 80+80 signaling occur in scan dumps.
        // In the revised form the first segment is the primary 80 MHz.
        let valid_80 = |ch| matches!(ch, 42 | 58 | 106 | 122 | 138 | 155 | 171);
        let valid_160 = |ch| matches!(ch, 50 | 114 | 163);
        let (center, width, other_80) = match (width, second) {
            (2, 0)
                if valid_160(first)
                    && matches!(primary.abs_diff(frequency(first)), 10 | 30 | 50 | 70) =>
            {
                (first, 160, None)
            }
            _ if !valid_80(first) || !matches!(primary.abs_diff(frequency(first)), 10 | 30) => {
                return None;
            }
            (1, 0) => (first, 80, None),
            (1, _) if valid_160(second) && first.abs_diff(second) == 8 => (second, 160, None),
            (1 | 3, _) if valid_80(second) && first.abs_diff(second) > 16 => {
                (first, 80, Some(frequency(second)))
            }
            _ => return None,
        };
        Some(Self {
            center: frequency(center),
            width,
            other_80,
        })
    }

    fn from_elements(primary: u32, mut ies: &[u8]) -> Option<Self> {
        let mut ht = None;
        let mut vht = None;
        while !ies.is_empty() {
            let (&[tag, len], tail) = ies.split_first_chunk()?;
            let (data, rest) = tail.split_at_checked(usize::from(len))?;
            ies = rest;
            match tag {
                61 if len == 22 && ht.is_none() => ht = Some(data),
                192 if len == 5 && vht.is_none() => vht = Some(data),
                61 | 192 => return None,
                _ => (),
            }
        }
        if let Some(op) = vht
            && op[0] != 0
            && primary >= 5000
        {
            return Self::vht(primary, op[0], op[1], op[2]);
        }
        let ht = ht?;
        let base = if primary < 5000 { 2407 } else { 5000 };
        if base + u32::from(ht[0]) * 5 != primary {
            return None;
        }
        let center = match ht[1] & 7 {
            5 => primary + 10, // secondary above, 40 MHz allowed
            7 => primary - 10, // secondary below
            _ => return None,
        };
        Some(Self {
            center,
            width: 40,
            other_80: None,
        })
    }
}

pub(in crate::session::wifi) fn nearby_channels(results: &[u8]) -> Nearby {
    const { assert!(CHANNELS.len() <= u16::BITS as usize) };
    let mut nearby = Nearby::default();
    for row in values(results, BSS) {
        if !number(row, BSS_SEEN_MS_AGO).is_some_and(|ms| ms < 25_000) {
            continue;
        }
        let Some(primary) = number(row, BSS_FREQUENCY) else {
            continue;
        };
        match primary {
            2412..=2472 if (primary - 2412).is_multiple_of(5) => (),
            5180..=5720 if (primary - 5180).is_multiple_of(20) => (),
            5745..=5885 if (primary - 5745).is_multiple_of(20) => (),
            _ => continue,
        }
        let weight = match number(row, BSS_SIGNAL_MBM).map(|v| v as i32) {
            Some(-6_500..=0) => u32::from(STRONG_AP),
            Some(-8_000..=-6_501) => 3,
            _ => 1,
        };
        // Count each BSS once. Some drivers expose only one set of IEs.
        // With no usable width information keep the primary alone.
        let elements = [BSS_INFORMATION_ELEMENTS, BSS_BEACON_IES]
            .into_iter()
            .filter_map(|id| get(row, id));
        let spectrum = elements
            .clone()
            .find_map(|ies| Spectrum::from_elements(primary, ies))
            .unwrap_or(Spectrum {
                center: primary,
                width: 20,
                other_80: None,
            });
        let utilization = elements.filter_map(load).max();
        let mut covered = 0u16;
        for (index, ch) in CHANNELS.into_iter().enumerate() {
            let overlap = spectrum.overlap(frequency(ch));
            let cost = (weight * overlap).div_ceil(20) as u16;
            nearby.costs[index] = nearby.costs[index].saturating_add(cost);
            if overlap > 0 && weight >= 3 && ch >= 36 {
                nearby.utilization[index] = nearby.utilization[index].max(utilization);
            }
            if spectrum.width >= 80 && cost >= STRONG_AP {
                covered |= 1 << index;
            }
        }
        for (i, mask) in nearby.wide.iter_mut().enumerate() {
            if covered & (1 << i) != 0 {
                *mask |= covered;
            }
        }
    }
    nearby
}

#[cfg(test)]
mod tests {
    use super::super::Attributes;
    use super::*;

    #[test]
    fn audio_channels_load_is_optional_and_rejects_ambiguous_or_truncated_reports() {
        let valid = [11, 5, 30, 0, 87, 0, 0];
        assert_eq!(load(&valid), Some(87));
        assert_eq!(load(&[11, 5, 1, 0, 0, 0, 0]), Some(0));
        assert_eq!(load(&[11, 3, 3, 0, 240]), None);
        assert_eq!(load(&valid[..6]), None);
        assert_eq!(load(&[valid, valid].concat()), None);
        assert_eq!(load(&[]), None);
    }

    fn occupied(mhz: u32, ies: &[u8], beacon: &[u8]) -> Vec<(u8, u16)> {
        let mut row = Attributes::default();
        row.number(BSS_FREQUENCY, mhz);
        row.number(BSS_SEEN_MS_AGO, 100);
        row.number(BSS_SIGNAL_MBM, -5800i32 as u32);
        row.put(BSS_INFORMATION_ELEMENTS, ies);
        row.put(BSS_BEACON_IES, beacon);
        let mut dump = Attributes::default();
        dump.put(BSS | 0x8000, row.bytes());
        CHANNELS
            .into_iter()
            .zip(nearby_channels(dump.bytes()).costs)
            .filter(|&(_, cost)| cost != 0)
            .collect()
    }

    fn ht(primary: u8, flags: u8) -> [u8; 24] {
        let mut ies = [0; 24];
        ies[..4].copy_from_slice(&[61, 22, primary, flags]);
        ies
    }

    #[test]
    fn audio_channels_count_the_whole_80_mhz_network_once_per_bss() {
        let mut ies = ht(149, 5).to_vec();
        ies.extend([192, 5, 1, 155, 0, 255, 255]);
        let block = [(149, 8), (153, 8), (157, 8), (161, 8)];
        assert_eq!(occupied(5745, &ies, &ies), block);
        assert_eq!(occupied(5745, &ies, &[]), block);
        assert_eq!(occupied(5745, &[], &ies), block);
        assert_eq!(occupied(5805, &ies[24..], &[]), block);
    }

    #[test]
    fn audio_channels_count_both_160_and_split_80_signaling_formats() {
        for (primary, op) in [
            (5260, [1, 58, 50]),
            (5180, [2, 50, 0]),
            (5745, [1, 155, 42]),
            (5180, [3, 42, 155]),
        ] {
            let [width, first, second] = op;
            let ies = [192, 5, width, first, second, 255, 255];
            let mut expected = vec![(36, 8), (40, 8), (44, 8), (48, 8)];
            if second == 42 || second == 155 {
                expected.extend([(149, 8), (153, 8), (157, 8), (161, 8)]);
            }
            assert_eq!(occupied(primary, &ies, &[]), expected);
        }
    }

    #[test]
    fn audio_channels_include_ht_secondary_and_partial_24_ghz_overlap() {
        assert_eq!(occupied(5180, &ht(36, 5), &[]), [(36, 8), (40, 8)]);
        assert_eq!(occupied(5200, &ht(40, 7), &[]), [(36, 8), (40, 8)]);
        // A nearby AP can be on a channel outside Xax's permitted list.
        assert_eq!(occupied(2422, &[], &[]), [(1, 4), (6, 2)]);
        assert_eq!(occupied(2412, &ht(1, 5), &[]), [(1, 8), (6, 6)]);
    }

    #[test]
    fn audio_channels_missing_or_invalid_width_only_counts_the_primary() {
        for ies in [
            &[][..],
            &[192, 5, 1, 155],
            &[192, 5, 1, 42, 0, 0, 0],
            &[192, 5, 1, 155, 156, 0, 0],
            &[192, 5, 1, 155, 0, 0, 0, 0],
            &[192, 5, 1, 155, 0, 0, 0, 192, 5, 1, 155, 0, 0, 0],
            &ht(36, 5),
            &ht(149, 4),
        ] {
            assert_eq!(occupied(5745, ies, &[]), [(149, 8)]);
        }
        assert!(occupied(6000, &[192, 5, 1, 155, 0, 0, 0], &[]).is_empty());
    }
}
