// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Per-station power saving for a shared radio. No profile changes.
use super::{Attributes, IFINDEX, IFTYPE, Nl80211, STATION, WIPHY, invalid, number, query};
use std::io;

// linux/nl80211.h
const SET_POWER_SAVE: u8 = 61;
const GET_POWER_SAVE: u8 = 62;
const PS_STATE: u16 = 93;

fn station(info: &[u8], phy: u32) -> io::Result<Attributes> {
    if number(info, WIPHY) != Some(phy) || number(info, IFTYPE) != Some(STATION) {
        return Err(io::Error::other("shared Wi-Fi station changed"));
    }
    // query() already checked the kernel's ifindex against the original.
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, number(info, IFINDEX).ok_or_else(invalid)?);
    Ok(attrs)
}

fn state(data: &[u8]) -> io::Result<bool> {
    match number(data, PS_STATE) {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(invalid()),
    }
}

fn read(nl: &Nl80211, parent: u32, phy: u32) -> io::Result<(Attributes, bool)> {
    let attrs = station(&query(nl, parent)?, phy)?;
    let enabled = state(&nl.query(GET_POWER_SAVE, &attrs)?)?;
    Ok((attrs, enabled))
}

pub(in crate::session::wifi) fn enabled(parent: u32, phy: u32) -> io::Result<bool> {
    Ok(read(&Nl80211::open()?, parent, phy)?.1)
}

pub(in crate::session::wifi) fn set(parent: u32, phy: u32, enabled: bool) -> io::Result<()> {
    let nl = Nl80211::open()?;
    let (mut attrs, current) = read(&nl, parent, phy)?;
    if current == enabled {
        return Ok(());
    }
    attrs.number(PS_STATE, u32::from(enabled));
    nl.apply(SET_POWER_SAVE, &attrs)?;
    if read(&nl, parent, phy)?.1 != enabled {
        return Err(io::Error::other("Wi-Fi power saving did not change"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_selected_station_can_change_power_saving() {
        let mut info = Attributes::default();
        info.number(WIPHY, 8);
        info.number(IFINDEX, 10);
        assert!(station(info.bytes(), 8).is_err());
        info.number(IFTYPE, STATION);
        assert!(station(info.bytes(), 9).is_err());
        let target = station(info.bytes(), 8).unwrap();
        assert_eq!(number(target.bytes(), IFINDEX), Some(10));
        let mut ap = Attributes::default();
        ap.number(WIPHY, 8);
        ap.number(IFINDEX, 11);
        ap.number(IFTYPE, super::super::AP);
        assert!(station(ap.bytes(), 8).is_err());
    }

    #[test]
    fn power_state_requires_a_known_native_u32() {
        let mut attrs = Attributes::default();
        assert!(state(attrs.bytes()).is_err());
        attrs.put(PS_STATE, &[1]);
        assert!(state(attrs.bytes()).is_err());
        for (value, expected) in [(0, Some(false)), (1, Some(true)), (2, None)] {
            let mut attrs = Attributes::default();
            attrs.number(PS_STATE, value);
            assert_eq!(state(attrs.bytes()).ok(), expected);
        }
    }
}
