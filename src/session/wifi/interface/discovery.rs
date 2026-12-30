// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! A single passive listen before automatic channel selection. During play
//! use the same scan notifications to protect the managed connection.
use super::*;
use crate::session::wifi::audio_channels::outside_station_block;
use nix::{
    poll::{PollFd, PollFlags, poll},
    sys::socket::{self, NetlinkAddr},
};
use std::os::fd::{AsFd, AsRawFd};

const TRIGGER_SCAN: u8 = 33;
const MAX_NUM_SCAN_SSIDS: u16 = 43;
const NEW_SCAN_RESULTS: u8 = 34;
const SCAN_ABORTED: u8 = 35;
const SCAN_FREQUENCIES: u16 = 44;
const GET_SURVEY: u8 = 50;
const SURVEY_INFO: u16 = 84;
const SCAN_SSIDS: u16 = 45;
const WAIT: Duration = Duration::from_millis(1200);

// An associated radio may need to visit its home channel between dwells.
// Extend the deadline only when the driver announces the expected scan.
// A missing start notification retains the short wait. Never restart the clock.
fn budget(requested: &[u8], observed: &[u8]) -> Duration {
    // The kernel renumbers the list from zero. Compare the actual MHz
    // values. An unrelated start cannot increase the startup wait.
    if !attributes(observed)
        .map(|(_, f)| f)
        .eq(attributes(requested).map(|(_, f)| f))
    {
        return WAIT;
    }
    let channels = attributes(requested).take(5).count() as u64;
    Duration::from_millis(500 + 600 * channels).max(WAIT)
}

pub(super) fn supported(phy: &[u8]) -> bool {
    // A regular scan is often absent from SUPPORTED_COMMANDS even
    // on drivers which publish a positive scan limit (e.g. mt7921e).
    capabilities::supports_command(phy, TRIGGER_SCAN)
        || matches!(get(phy, MAX_NUM_SCAN_SSIDS), Some([1..=255]))
}

fn request(parent: u32, wifi: u8, channels: &[u8], cache: &Nearby) -> Option<Attributes> {
    let mut frequencies = Attributes::default();
    let mut count = 0;
    for (i, ch) in CHANNELS.into_iter().enumerate() {
        if !outside_station_block(wifi, ch) || !channels.contains(&ch) {
            continue;
        }
        // A recent off-channel BSS indicates a recent search (often
        // part of the station's move to 5 GHz). Reuse those results.
        if cache.costs[i] > 0 {
            return None;
        }
        count += 1;
        frequencies.number(count, frequency(ch));
    }
    if count == 0 {
        return None; // An empty frequency list would request every band.
    }
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, parent);
    attrs.put(SCAN_FREQUENCIES | 0x8000, frequencies.bytes());
    // Omitting SCAN_SSIDS requests passive listening, not a wildcard probe.
    Some(attrs)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum Event<'a> {
    Passive(&'a [u8]),
    Refresh,
    Other,
    Done,
    Aborted,
}

pub(super) fn event(bytes: &[u8], family: u16, phy: u32, parent: u32) -> Option<Event<'_>> {
    let (h, data) = bytes.split_first_chunk::<20>()?;
    if u32::from_ne_bytes(h[..4].try_into().ok()?) as usize != bytes.len()
        || h[4..6] != family.to_ne_bytes()
        || h[6..16] != [0; 10]
    {
        return None;
    }
    let [Some(radio), Some(device), frequencies, ssids] =
        netlink::fields(data, [WIPHY, IFINDEX, SCAN_FREQUENCIES, SCAN_SSIDS])?
    else {
        return None;
    };
    if radio != phy.to_ne_bytes() || device != parent.to_ne_bytes() {
        return None;
    }
    match h[16] {
        TRIGGER_SCAN => {
            // A desktop network list makes a wildcard request across
            // channels. Leave directed, passive and single-channel scans alone.
            let list = frequencies.unwrap_or_default();
            if list.is_empty()
                || attributes(list).filter(|(_, v)| v.len() == 4).count() * 8 != list.len()
            {
                return Some(Event::Other);
            }
            // An empty nest means passive. A single empty SSID means
            // wildcard. Preserve mixed requests including hidden networks.
            match ssids {
                Some([]) => Some(Event::Passive(list)),
                Some(s) if s.len() == 4 && get(s, 0) == Some(&[]) && list.len() >= 16 => {
                    Some(Event::Refresh)
                }
                _ => Some(Event::Other),
            }
        }
        NEW_SCAN_RESULTS => Some(Event::Done),
        SCAN_ABORTED => Some(Event::Aborted),
        _ => None,
    }
}

pub(super) fn subscribe(nl: &Nl80211) -> io::Result<std::os::fd::OwnedFd> {
    let group = nl.scan.ok_or(io::ErrorKind::Unsupported)?;
    let events = netlink::listener()?;
    netlink::subscribe(&events, group)?;
    Ok(events)
}

fn listen(nl: &Nl80211, parent: u32, phy: u32, attrs: &Attributes) -> io::Result<()> {
    let events = subscribe(nl)?;
    let requested = get(attrs.bytes(), SCAN_FREQUENCIES).ok_or(io::ErrorKind::InvalidInput)?;
    let start = Instant::now();
    let mut limit = WAIT;
    nl.apply(TRIGGER_SCAN, attrs)?;
    let mut buf = [0u8; 4096];
    loop {
        let remaining = limit.saturating_sub(start.elapsed()).as_millis() as u16;
        if remaining == 0
            || poll(
                &mut [PollFd::new(events.as_fd(), PollFlags::POLLIN)],
                remaining,
            )? == 0
        {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let (n, sender) = socket::recvfrom::<NetlinkAddr>(events.as_raw_fd(), &mut buf)?;
        if sender.is_some_and(|addr| addr.pid() == 0)
            && let Some(event) = event(&buf[..n], nl.family, phy, parent)
        {
            match event {
                Event::Passive(list) => limit = budget(requested, list),
                Event::Done => return Ok(()),
                Event::Aborted => return Err(io::ErrorKind::Interrupted.into()),
                Event::Other | Event::Refresh => (),
            }
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Usage {
    active: u64,
    busy: Option<u64>,
    rx: Option<u64>,
    tx: u64,
}

impl Usage {
    fn parse(row: &[u8]) -> Option<Self> {
        // NL80211_SURVEY_INFO_{TIME,TIME_BUSY,TIME_RX,TIME_TX}, in ms.
        let [active, busy, rx, tx] = netlink::fields(row, [4, 5, 7, 8])?;
        let time = |b: &[u8]| Some(u64::from_ne_bytes(b.try_into().ok()?));
        let row = Self {
            active: time(active?)?,
            busy: busy.and_then(time),
            rx: rx.and_then(time),
            tx: tx.and_then(time).unwrap_or(0),
        };
        (row.busy.or(row.rx).is_some()
            && row.tx <= row.active
            && row.busy.max(row.rx)? <= row.active)
            .then_some(row)
    }

    // Compare only the time actually spent listening in this scan.
    // Lifetime counters can include hours of Xax's own transmissions.
    fn utilization(self, before: Self) -> Option<u8> {
        let active = self.active.checked_sub(before.active)?;
        if !(40..=1500).contains(&active) {
            return None;
        }
        let tx = self.tx.checked_sub(before.tx)?;
        let busy = self
            .busy
            .zip(before.busy)
            .and_then(|(a, b)| a.checked_sub(b))
            .map(|v| v.saturating_sub(tx));
        // Some drivers report zero busy time even during reception.
        let rx = self.rx.zip(before.rx).and_then(|(a, b)| a.checked_sub(b));
        let used = busy.max(rx)?;
        (tx <= active && used <= active).then(|| (used * 255 / active) as u8)
    }
}

type Survey = [Option<Usage>; CHANNELS.len()];

fn usage(rows: &[u8]) -> Survey {
    let mut result = [None; CHANNELS.len()];
    let mut seen = [false; CHANNELS.len()];
    for row in values(rows, SURVEY_INFO) {
        let Some([Some(mhz), None]) = netlink::fields(row, [1, 3]) else {
            continue;
        };
        let Some(i) = CHANNELS
            .iter()
            .position(|&ch| mhz == frequency(ch).to_ne_bytes())
        else {
            continue;
        };
        result[i] = if seen[i] { None } else { Usage::parse(row) };
        seen[i] = true;
    }
    result
}

fn survey(nl: &Nl80211, parent: u32) -> Option<Survey> {
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, parent);
    Some(usage(&nl.dump(GET_SURVEY, &attrs).ok()?))
}

#[cfg(test)]
pub(super) fn probe(plan: &Plan, channels: &[u8], cache: &Nearby) {
    let listener = subscribe(&plan.nl).is_ok();
    let count = survey(&plan.nl, plan.parent).map(|rows| rows.iter().flatten().count());
    let stale = request(plan.parent, plan.scan[0], channels, cache).is_some();
    println!("Scan subscription {listener}, survey rows {count:?}, needs refresh {stale}.");
}

// No second scan attempt on a busy, missing or slow driver. Failure of
// this optional measurement cannot invalidate a working shared plan.
fn observations(
    cache: Nearby,
    parent: u32,
    wifi: u8,
    channels: &[u8],
    scan: bool,
    refresh: impl FnOnce(&Attributes) -> io::Result<Nearby>,
) -> Option<Nearby> {
    let Some(attrs) = request(parent, wifi, channels, &cache) else {
        return Some(cache);
    };
    // With only the station in the cache, a failed scan says nothing
    // about alternatives. A completed passive listen can be quiet.
    if !scan {
        return None;
    }
    refresh(&attrs)
        .inspect_err(|e| {
            eprintln!("Cannot survey separate Xbox channels ({e}). Keeping shared Wi-Fi.");
        })
        .ok()
}

impl Plan {
    pub(in crate::session::wifi) fn split_observations(
        &self,
        channels: &[u8],
        scan: bool,
    ) -> Option<Nearby> {
        let cache = cached_channels(self.parent);
        observations(cache, self.parent, self.scan[0], channels, scan, |attrs| {
            let nl = self.nl.independent()?;
            let before = survey(&nl, self.parent);
            let start = Instant::now();
            let result = listen(&nl, self.parent, self.phy, attrs);
            // A driver can update the cache without delivering the completion
            // notification. Accept only newly observed alternatives on timeout.
            if let Err(e) = result {
                if e.kind() == io::ErrorKind::TimedOut
                    && let Ok(rows) = scan_cache(&nl, self.parent)
                    && let fresh = nearby_channels(&rows)
                    && request(self.parent, self.scan[0], channels, &fresh).is_none()
                {
                    println!("Using refreshed Wi-Fi observations without a scan completion event.");
                    return Ok(fresh);
                }
                return Err(e);
            }
            let mut nearby = nearby_channels(&scan_cache(&nl, self.parent)?);
            if let Some(before) = before
                && let Some(after) = survey(&nl, self.parent)
            {
                for (i, load) in nearby.airtime.iter_mut().enumerate() {
                    *load = after[i].zip(before[i]).and_then(|(a, b)| a.utilization(b));
                }
            }
            println!(
                "Passive Wi-Fi channel scan completed in {} ms.",
                start.elapsed().as_millis()
            );
            Ok(nearby)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_split_scan_wait_scales_only_after_the_driver_starts() {
        let scan = request(27, 149, &CHANNELS, &Nearby::default()).unwrap();
        let requested = get(scan.bytes(), SCAN_FREQUENCIES).unwrap();
        let mut started = Attributes::default();
        for (i, ch) in [36, 40, 44, 48, 165].into_iter().enumerate() {
            started.number(i as u16, frequency(ch));
        }
        let list = started.bytes();
        assert_eq!(budget(requested, &[]), WAIT);
        assert_eq!(budget(requested, &list[..32]), WAIT);
        assert_eq!(budget(requested, &list[8..]), WAIT);
        assert_eq!(budget(&requested[..8], &list[..8]), WAIT);
        assert_eq!(
            budget(&requested[..32], &list[..32]),
            Duration::from_millis(2900)
        );
        let elapsed = Duration::from_millis(1750);
        assert_eq!(budget(requested, list).saturating_sub(elapsed), elapsed);
        let many = [list, list].concat();
        assert_eq!(budget(&many, &many), Duration::from_millis(3500));
    }

    #[test]
    fn play_scans_recognize_wildcard_searches_for_the_right_station_only() {
        let notification = |ssids: &[&[u8]], mhz: &[u32]| {
            let mut attrs = Attributes::default();
            attrs.number(WIPHY, 3);
            attrs.number(IFINDEX, 27);
            let mut names = Attributes::default();
            for (i, name) in ssids.iter().enumerate() {
                names.put(i as u16, name);
            }
            attrs.put(SCAN_SSIDS, names.bytes());
            let mut channels = Attributes::default();
            for (i, f) in mhz.iter().enumerate() {
                channels.number(i as u16, *f);
            }
            attrs.put(SCAN_FREQUENCIES, channels.bytes());
            let mut bytes = vec![0u8; 20];
            bytes.extend(attrs.bytes());
            let len = bytes.len() as u32;
            bytes[..4].copy_from_slice(&len.to_ne_bytes());
            bytes[4..6].copy_from_slice(&42u16.to_ne_bytes());
            bytes[16] = TRIGGER_SCAN;
            bytes
        };
        let bands = [2412, 5180, 5745];
        let list = notification(&[b""], &bands);
        assert_eq!(event(&list, 42, 3, 27), Some(Event::Refresh));
        let passive = notification(&[], &bands);
        assert!(matches!(
            event(&passive, 42, 3, 27),
            Some(Event::Passive(_))
        ));
        assert_eq!(event(&list, 42, 4, 27), None);
        assert_eq!(event(&list, 42, 3, 28), None);
        for request in [
            notification(&[b"", b"hidden"], &bands),
            notification(&[b"target"], &bands),
            notification(&[b""], &[5180]),
            notification(&[b""], &[]),
        ] {
            assert_eq!(event(&request, 42, 3, 27), Some(Event::Other));
        }
    }

    #[test]
    fn audio_split_requires_scan_capabilities_and_a_cache_miss() {
        let limits = |bytes: &[u8]| {
            let mut phy = Attributes::default();
            phy.put(MAX_NUM_SCAN_SSIDS, bytes);
            supported(phy.bytes())
        };
        assert!(limits(&[4]));
        assert!(!limits(&[0]));
        assert!(!limits(&[255, 255]));
        assert!(!supported(&[]));
        let mut phy = Attributes::default();
        let mut commands = Attributes::default();
        commands.number(1, u32::from(TRIGGER_SCAN));
        phy.put(capabilities::SUPPORTED_COMMANDS, commands.bytes());
        assert!(supported(phy.bytes()));

        let mut cache = Nearby::default();
        cache.costs[7] = 20; // the connected station alone is not a scan
        assert!(
            observations(cache, 12, 149, &CHANNELS, false, |_| {
                panic!("unsupported card")
            })
            .is_none()
        );
        observations(cache, 12, 149, &[1, 11, 149, 161], true, |_| {
            panic!("no legal candidates")
        });
        for error in [
            io::ErrorKind::ResourceBusy,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::TimedOut,
            io::ErrorKind::Interrupted,
            io::ErrorKind::Unsupported,
        ] {
            assert!(observations(cache, 12, 149, &CHANNELS, true, |_| Err(error.into())).is_none());
        }
        assert!(observations(cache, 12, 149, &CHANNELS, true, |_| Ok(cache)).is_some());
        let refreshed = observations(cache, 12, 149, &CHANNELS, true, |_| {
            cache.costs[4] = 8;
            Ok(cache)
        })
        .unwrap();
        assert_eq!(refreshed.costs[4], 8);
        assert!(
            observations(refreshed, 12, 149, &CHANNELS, true, |_| {
                panic!("recent results")
            })
            .is_some()
        );
    }

    #[test]
    fn audio_split_scan_is_passive_and_cannot_expand_the_allowed_list() {
        for (station, legal, expected) in [
            (
                149,
                &[149, 161, 6, 40, 44, 165][..],
                &[5200, 5220, 5825][..],
            ),
            (36, &[1, 36, 40, 48, 153, 157], &[5765, 5785]),
            (1, &[1, 6, 11, 36, 149, 149], &[5180, 5745]),
        ] {
            let attrs = request(27, station, legal, &Nearby::default()).unwrap();
            assert_eq!(number(attrs.bytes(), IFINDEX), Some(27));
            assert_eq!(attributes(attrs.bytes()).count(), 2); // no SSIDs, flags, BSSID or IE
            let frequencies = get(attrs.bytes(), SCAN_FREQUENCIES).unwrap();
            let mhz = attributes(frequencies)
                .enumerate()
                .map(|(n, (id, v))| {
                    assert_eq!(n + 1, usize::from(id));
                    u32::from_ne_bytes(v.try_into().unwrap())
                })
                .collect::<Vec<_>>();
            assert_eq!(mhz, expected);
        }
    }

    #[test]
    fn audio_split_ignores_unrelated_or_malformed_scan_notifications() {
        let mut attrs = Attributes::default();
        attrs.number(WIPHY, 3);
        attrs.number(IFINDEX, 27);
        let mut bytes = vec![0u8; 20];
        bytes.extend(attrs.bytes());
        let len = bytes.len() as u32;
        bytes[..4].copy_from_slice(&len.to_ne_bytes());
        bytes[4..6].copy_from_slice(&42u16.to_ne_bytes());
        bytes[16] = TRIGGER_SCAN;
        assert_eq!(event(&bytes, 42, 3, 27), Some(Event::Other));
        bytes[16] = NEW_SCAN_RESULTS;
        assert_eq!(event(&bytes, 42, 3, 27), Some(Event::Done));
        assert_eq!(event(&bytes, 42, 3, 22), None);
        assert_eq!(event(&bytes, 42, 0, 27), None);
        assert_eq!(event(&bytes, 43, 3, 27), None);
        for n in 0..bytes.len() {
            assert_eq!(event(&bytes[..n], 42, 3, 27), None);
        }
        bytes[16] = SCAN_ABORTED;
        assert_eq!(event(&bytes, 42, 3, 27), Some(Event::Aborted));
        bytes[8] = 1;
        assert_eq!(event(&bytes, 42, 3, 27), None);
    }

    #[test]
    fn audio_split_survey_uses_only_valid_scan_deltas_and_accepts_rx_without_busy() {
        let dump = |active: u64, busy: u64, rx: u64, tx: u64, current: bool| {
            let mut row = Attributes::default();
            row.number(1, 5200);
            if current {
                row.put(3, &[]);
            }
            for (id, value) in [(4, active), (5, busy), (7, rx), (8, tx)] {
                row.put(id, &value.to_ne_bytes());
            }
            let mut survey = Attributes::default();
            survey.put(SURVEY_INFO | 0x8000, row.bytes());
            survey.bytes().to_vec()
        };
        let old = dump(10_000, 0, 1000, 25, false);
        let start = usage(&old)[2].unwrap();
        let delta = |bytes: Vec<u8>| usage(&bytes)[2]?.utilization(start);
        assert_eq!(delta(dump(10100, 0, 1020, 25, false)), Some(51));
        assert_eq!(delta(dump(10100, 41, 1020, 26, false)), Some(102));
        assert_eq!(delta(dump(10001, 0, 1001, 25, false)), None);
        assert_eq!(delta(dump(0, 0, 0, 0, false)), None);
        assert_eq!(delta(dump(10100, 200, 1020, 25, false)), None);
        assert_eq!(delta(dump(10100, 0, 1040, 25, true)), None);
        assert!(usage(&[old.clone(), old].concat())[2].is_none());
        assert!(usage(&[]).iter().all(Option::is_none));
    }
}
