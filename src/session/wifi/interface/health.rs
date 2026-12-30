// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! A shared radio can still report its channel after all reception stops.
//! Observe Linux's counters on the guard thread. Never probe the network,
//! interrupt scans or reset a user's Wi-Fi device.
use super::{
    Attributes, IFINDEX, MAC, Mac, Nl80211, attributes, get, last_seen_ms, number, scan_cache,
};
use std::{collections::VecDeque, fs, path::PathBuf};

// linux/nl80211.h, including the nested station info attributes.
const GET_STATION: u8 = 17;
const STA_INFO: u16 = 21;
const RX_PACKETS: u16 = 9;
const TX_PACKETS: u16 = 10;
const TX_FAILED: u16 = 12;
const BEACON_RX: u16 = 29;
const BSS_PARAM: u16 = 15;
const BSS_BEACON_INTERVAL: u16 = 5;

fn station_dump(nl: &Nl80211, parent: u32) -> Option<Vec<u8>> {
    let mut attrs = Attributes::default();
    attrs.number(IFINDEX, parent);
    nl.dump(GET_STATION, &attrs).ok()
}

fn station_info(data: &[u8], parent: u32) -> Option<&[u8]> {
    if number(data, IFINDEX)? != parent {
        return None;
    }
    // A station dump can contain other peers on the same interface.
    let mut peers = attributes(data).filter(|&(kind, _)| kind == STA_INFO);
    let (_, info) = peers.next()?;
    peers.next().is_none().then_some(info)
}

// Only a fresh, unambiguous station signal above the supplicant's
// roaming threshold can justify cutting short a network list refresh.
pub(super) fn strong_station(nl: &Nl80211, parent: u32) -> bool {
    station_dump(nl, parent)
        .as_deref()
        .and_then(|data| station_info(data, parent))
        .is_some_and(strong_signal)
}

fn strong_signal(info: &[u8]) -> bool {
    // NL80211_STA_INFO_INACTIVE_TIME, SIGNAL and SIGNAL_AVG.
    let Some([Some(idle), Some([current]), average]) = super::netlink::fields(info, [1, 7, 13])
    else {
        return false;
    };
    let strong = |v: u8| (-64..=-1).contains(&(v as i8));
    <[u8; 4]>::try_from(idle).is_ok_and(|v| u32::from_ne_bytes(v) < 5000)
        && strong(*current)
        && average.is_none_or(|v| matches!(v, [value] if strong(*value)))
}

#[test]
fn play_scans_preserve_weak_stale_or_unknown_station_recovery() {
    let allow = |ms, current: i8, avg: Option<i8>| {
        let mut info = Attributes::default();
        info.number(1, ms);
        info.put(7, &[current as u8]);
        if let Some(value) = avg {
            info.put(13, &[value as u8]);
        }
        strong_signal(info.bytes())
    };
    assert!(allow(128, -59, Some(-58)));
    assert!(allow(200, -64, None));
    assert!(!allow(200, -65, Some(-59)));
    assert!(!allow(200, -50, Some(-65)));
    assert!(!allow(5000, -55, None));
    assert!(!allow(0, 0, None));
    assert!(!strong_signal(&[]));
}

fn beacon_interval(info: &[u8]) -> Option<u16> {
    let bytes = get(get(info, BSS_PARAM)?, BSS_BEACON_INTERVAL)?;
    let interval = u16::from_ne_bytes(bytes.try_into().ok()?);
    (interval != 0).then_some(interval)
}

pub(super) fn station_interval(nl: &Nl80211, parent: u32) -> Option<u16> {
    let data = station_dump(nl, parent)?;
    beacon_interval(station_info(&data, parent)?)
}

#[derive(Clone, Copy)]
struct Sample {
    peer: Mac,
    monitor: u64,
    rx: u32,
    tx: u32,
    failed: Option<u32>,
    beacons: Option<u64>,
}

impl Sample {
    fn parse(data: &[u8], parent: u32, monitor: u64) -> Option<Self> {
        let info = station_info(data, parent)?;
        Some(Self {
            peer: get(data, MAC)?.try_into().ok()?,
            monitor,
            rx: number(info, RX_PACKETS)?,
            tx: number(info, TX_PACKETS)?,
            failed: number(info, TX_FAILED),
            beacons: get(info, BEACON_RX)
                .and_then(|b| b.try_into().ok())
                .map(u64::from_ne_bytes),
        })
    }
}

const CHECKS: usize = 8;
const ACTIVE_MONITOR_TIMEOUT_CHECKS: usize = 30;
const MIN_TX: u32 = 3;
const STALE_MS: u32 = CHECKS as u32 * 1000;

fn stale_station(nl: &Nl80211, parent: u32, mhz: u32) -> Option<Sample> {
    let station = Sample::parse(&station_dump(nl, parent)?, parent, 0)?;
    let cache = scan_cache(nl, parent).ok()?;
    let age = last_seen_ms(&cache, &station.peer, mhz, true)?;
    (age >= STALE_MS).then_some(station)
}

fn still_silent(first: Sample, last: Sample) -> bool {
    first.peer == last.peer
        && first.rx == last.rx
        && first.beacons == last.beacons
        && last.tx.saturating_sub(first.tx) >= MIN_TX
}

// An affected station can stay associated after a previous session froze.
// Check before requesting any scan, roam or additional radio interface.
// An idle card with firmware beacon filtering is inconclusive.
pub(super) fn stalled_before_start(nl: &Nl80211, parent: u32, mhz: u32) -> bool {
    let Some(first) = stale_station(nl, parent, mhz) else {
        return false;
    };
    std::thread::sleep(std::time::Duration::from_secs(2));
    stale_station(nl, parent, mhz).is_some_and(|last| still_silent(first, last))
}

// Some drivers omit BEACON_RX but refresh the associated BSS on each
// beacon. Learn this only from two fresh observations a guard tick apart
// while the monitor is receiving. An old scan entry alone proves nothing.
#[derive(Default, PartialEq)]
enum BeaconCache {
    #[default]
    Unknown,
    Fresh,
    Updating,
    Unavailable,
}

#[derive(Default)]
struct Progress {
    history: VecDeque<Sample>,
    missing: bool,
    saw_beacons: bool,
    cache: BeaconCache,
    saw_monitor: bool,
    monitor_received: bool,
    received: bool,
    timeout_left: usize,
    suspect: bool,
    frozen: Option<Sample>,
}

impl Progress {
    #[cfg(test)]
    fn stalled(&mut self, sample: Option<Sample>, timed_out: bool) -> bool {
        self.observe(sample, timed_out, |_| None)
    }

    fn observe(
        &mut self,
        sample: Option<Sample>,
        timed_out: bool,
        age_ms: impl Fn(&Mac) -> Option<u32>,
    ) -> bool {
        self.received = false;
        let Some(now) = sample else {
            // One lost sample is neither reception nor evidence of a stall.
            // Discard stale evidence if telemetry stays unavailable.
            if self.missing {
                self.history.clear();
                self.saw_beacons = false;
                self.suspect = false;
            }
            self.missing = true;
            self.cache = BeaconCache::Unknown;
            self.timeout_left = 0;
            self.saw_monitor = false;
            return false;
        };
        self.missing = false;
        // Losing telemetry invalidates the stall window, but does not
        // establish that it is safe to ask a silent station to roam.
        // Rebase counters that reset and retain unavailable beacon counts.
        if let Some(last) = self.frozen {
            let recovered = now.peer != last.peer
                || now.rx > last.rx
                || now.monitor > last.monitor
                || now.beacons.zip(last.beacons).is_some_and(|(a, b)| a > b);
            self.frozen = (!recovered).then_some(Sample {
                beacons: now.beacons.or(last.beacons),
                ..now
            });
        }
        self.monitor_received |= now.monitor != 0;
        let prev = self.history.back().copied().unwrap_or(now);
        let reset = now.peer != prev.peer
            || now.rx < prev.rx
            || now.tx < prev.tx
            || now.beacons < prev.beacons
            || now.monitor < prev.monitor
            || now.failed < prev.failed;
        if reset || now.beacons.is_some() {
            self.cache = BeaconCache::Unknown;
        }
        if reset {
            self.saw_beacons = false;
        } else if let (Some(old), Some(new)) = (prev.beacons, now.beacons)
            && new > old
        {
            self.saw_beacons = true;
        }
        self.saw_monitor = !reset && (self.saw_monitor || now.monitor > prev.monitor);
        // Only read the cache during calibration or to corroborate a
        // suspected freeze. Normal input needs no periodic scan dumps.
        let calibrate = !reset
            && now.beacons.is_none()
            && now.monitor > prev.monitor
            && matches!(self.cache, BeaconCache::Unknown | BeaconCache::Fresh);
        if calibrate {
            self.cache = match age_ms(&now.peer) {
                Some(0..=750) if self.cache == BeaconCache::Fresh => BeaconCache::Updating,
                Some(0..=750) => BeaconCache::Fresh,
                _ => BeaconCache::Unavailable,
            };
        }
        self.received = !reset && now.rx > prev.rx;
        if reset || now.rx != prev.rx || now.beacons != prev.beacons {
            self.history.clear();
            self.suspect = false;
        }
        if self.history.is_empty() || now.monitor != prev.monitor {
            self.timeout_left = 0;
        } else if timed_out {
            // A quiet station may send its first burst well after the last
            // pad times out. Only extend that evidence if the monitor was
            // receiving before the freeze. The TX window stays at 8 checks.
            self.timeout_left = if self.saw_monitor {
                ACTIVE_MONITOR_TIMEOUT_CHECKS
            } else {
                CHECKS
            };
        } else {
            self.timeout_left = self.timeout_left.saturating_sub(1);
        }
        // A rolling window lets a full-radio outage start at any point
        // during a quiet station interval. Never accumulate idle TX forever.
        self.history.push_back(now);
        if self.history.len() <= CHECKS {
            return false;
        }
        // A service started on an already stalled station has no controller
        // timeout or beacon history. Require outgoing traffic in two separate
        // windows and a monitor that has never received even one packet.
        let earlier = if self.history.len() > 2 * CHECKS {
            self.history.pop_front()
        } else {
            None
        };
        let start = self.history[self.history.len() - CHECKS - 1];
        let dead_on_start =
            !self.monitor_received && earlier.is_some_and(|first| start.tx - first.tx >= MIN_TX);
        let failures = start.failed.zip(now.failed).map(|(a, b)| b - a);
        let tx = now.tx - start.tx;
        let sending = tx >= MIN_TX;
        // Monitor traffic cannot disprove a station failure. Weaker
        // evidence requires silence on both paths for the entire window.
        let both = now.monitor == start.monitor;
        let timeout = self.timeout_left > 0;
        let age = if both && (sending || timeout) && self.cache == BeaconCache::Updating {
            age_ms(&now.peer)
        } else {
            None
        };
        let stale = age.is_some_and(|ms| ms >= STALE_MS);
        if both && sending {
            self.frozen.get_or_insert(now);
        }
        let stalled = failures.is_some_and(|n| n >= MIN_TX)
            || (both && sending && (self.saw_beacons || timeout || dead_on_start))
            || stale;
        let warned = self.suspect;
        self.suspect = (both || self.saw_beacons) && !stalled && (sending || self.suspect);
        if stalled || (self.suspect && !warned) {
            let state = if stalled { "stalled" } else { "silent" };
            let failed = failures.map_or_else(|| "unavailable".to_owned(), |n| n.to_string());
            let monitor = now.monitor - start.monitor;
            let since = if self.monitor_received {
                ""
            } else {
                " since startup"
            };
            let beacons = if let Some(ms) = age {
                format!("unavailable, associated AP last seen {ms} ms ago")
            } else if now.beacons.is_some() {
                "0".into()
            } else {
                "unavailable".into()
            };
            eprintln!(
                "Shared Wi-Fi reception {state} · last {CHECKS} checks · station RX 0, TX {tx}, TX failures {failed}, beacon RX {beacons}, monitor RX {monitor}{since}."
            );
        }
        stalled
    }
}

pub(super) struct Watch {
    monitor: PathBuf,
    mhz: u32,
    nl: Nl80211,
    progress: Progress,
}

impl Watch {
    pub fn new(name: &str, mhz: u32) -> std::io::Result<Self> {
        Ok(Self {
            mhz,
            monitor: PathBuf::from("/sys/class/net")
                .join(name)
                .join("statistics/rx_packets"),
            // A missing or late statistics reply must never invalidate a
            // subsequent channel check on the main guard socket.
            nl: Nl80211::open().map_err(|e| {
                std::io::Error::new(
                    e.kind(),
                    format!("cannot monitor shared Wi-Fi reception: {e}"),
                )
            })?,
            progress: Progress::default(),
        })
    }

    fn sample(&self, parent: u32) -> Option<Sample> {
        let monitor = fs::read_to_string(&self.monitor)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let data = station_dump(&self.nl, parent)?;
        Sample::parse(&data, parent, monitor)
    }

    pub(super) fn receiving(&self) -> bool {
        self.progress.received
    }

    pub(super) fn suppress_return(&self) -> bool {
        self.progress.frozen.is_some()
    }

    pub fn stalled(&mut self, parent: u32, timed_out: bool) -> bool {
        let missing = self.progress.missing;
        let stalled = self
            .progress
            .observe(self.sample(parent), timed_out, |peer| {
                let results = scan_cache(&self.nl, parent).ok()?;
                last_seen_ms(&results, peer, self.mhz, true)
            });
        if self.progress.missing && !missing {
            eprintln!("Shared Wi-Fi counters unavailable. Reception monitoring is paused.");
        }
        stalled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "read counters on a running shared session with XAX_TEST_WIFI set"]
    fn linux_wifi_shared_reception() -> std::io::Result<()> {
        use super::super::{FREQ, SSID, WIPHY, index, query, valid_name};
        use std::{io, path::Path, thread, time::Duration};
        let name = std::env::var("XAX_TEST_WIFI").unwrap_or_default();
        if !valid_name(&name) {
            return Err(io::Error::other("set XAX_TEST_WIFI to the shared station"));
        }
        let parent = index(&Path::new("/sys/class/net").join(name))?;
        let station = query(&Nl80211::open()?, parent)?;
        let identified = get(&station, SSID)
            .is_some_and(|ssid| (1..=32).contains(&ssid.len()) && ssid.iter().any(|&b| b != 0));
        println!("Station provides a network identity for passive history: {identified}");
        let phy = number(&station, WIPHY).unwrap();
        let mhz = number(super::super::station_link(&station)?, FREQ).unwrap();
        let mut watch = Watch::new(&format!("xax{phy}rx"), mhz).unwrap();
        let start = watch
            .sample(parent)
            .expect("missing shared station or monitor");
        for _ in 0..=CHECKS {
            assert!(!watch.stalled(parent, false));
            assert!(!watch.progress.missing);
            thread::sleep(Duration::from_secs(1));
        }
        let end = watch.sample(parent).unwrap();
        println!(
            "Station RX +{}, monitor RX +{}, beacon counter advancing {}, associated cache updating {}",
            end.rx.wrapping_sub(start.rx),
            end.monitor.wrapping_sub(start.monitor),
            watch.progress.saw_beacons,
            watch.progress.cache == BeaconCache::Updating
        );
        assert!(start.peer == end.peer && end.monitor > start.monitor);
        assert!(
            watch.progress.saw_beacons || watch.progress.cache == BeaconCache::Updating,
            "driver provided neither advancing beacon counts nor fresh associated BSS observations"
        );
        Ok(())
    }

    #[test]
    fn station_beacon_interval_is_a_nested_native_u16() {
        for (bytes, expected) in [
            (100u16.to_ne_bytes().to_vec(), Some(100)),
            (256u16.to_ne_bytes().to_vec(), Some(256)),
            (vec![0, 0], None),
            (vec![100], None),
        ] {
            let mut bss = Attributes::default();
            bss.put(BSS_BEACON_INTERVAL, &bytes);
            let mut info = Attributes::default();
            info.put(BSS_PARAM, bss.bytes());
            assert_eq!(beacon_interval(info.bytes()), expected);
        }
        assert_eq!(beacon_interval(&[]), None);
    }

    const LIVE: Sample = Sample {
        peer: [2, 1, 2, 3, 4, 5],
        monitor: 145_737,
        rx: 3322,
        tx: 291,
        failed: Some(0),
        beacons: Some(1200),
    };

    fn healthy() -> Progress {
        let mut state = Progress::default();
        assert!(!state.stalled(
            Some(Sample {
                beacons: Some(1190),
                ..LIVE
            }),
            false
        ));
        assert!(!state.stalled(Some(LIVE), false));
        state
    }

    #[test]
    fn frozen_station_and_monitor_require_sustained_loss() {
        let mut state = healthy();
        let stuck = Sample { tx: 339, ..LIVE };
        for _ in 0..7 {
            assert!(!state.stalled(Some(stuck), false));
        }
        assert!(state.stalled(Some(stuck), false));
    }

    #[test]
    fn either_receiver_can_clear_a_suspected_stall() {
        for resume in [
            Sample {
                rx: LIVE.rx + 1,
                ..LIVE
            },
            Sample {
                monitor: LIVE.monitor + 1,
                ..LIVE
            },
            Sample {
                beacons: Some(1201),
                ..LIVE
            },
        ] {
            let mut state = healthy();
            for _ in 0..7 {
                assert!(!state.stalled(Some(Sample { tx: 300, ..LIVE }), false));
            }
            assert!(!state.stalled(Some(Sample { tx: 301, ..resume }), false));
        }
    }

    #[test]
    fn monitor_traffic_cannot_hide_confirmed_station_failures() {
        let mut state = healthy();
        for n in 1..=8 {
            let sample = Sample {
                monitor: LIVE.monitor + u64::from(n),
                tx: LIVE.tx + n,
                failed: Some(n / 2),
                ..LIVE
            };
            assert_eq!(state.stalled(Some(sample), false), n == 8);
        }
    }

    #[test]
    fn healthy_reception_and_outgoing_traffic_alone_never_stop_sharing() {
        for live_station in [false, true] {
            let mut state = healthy();
            for n in 1..=32 {
                let sample = Sample {
                    monitor: LIVE.monitor + u64::from(n),
                    rx: LIVE.rx + if live_station { n } else { 0 },
                    tx: LIVE.tx + n,
                    failed: Some(if live_station { n } else { 0 }),
                    ..LIVE
                };
                assert!(!state.stalled(Some(sample), true));
            }
        }
    }

    #[test]
    fn a_single_lost_read_pauses_the_window_but_repeated_gaps_reset_it() {
        for missed in [1, 2] {
            let mut state = healthy();
            let sample = Sample { tx: 339, ..LIVE };
            for _ in 0..7 {
                assert!(!state.stalled(Some(sample), false));
            }
            for _ in 0..missed {
                assert!(!state.stalled(None, false));
            }
            assert_eq!(state.stalled(Some(sample), false), missed == 1);
        }
    }

    #[test]
    fn a_stall_can_begin_between_check_windows() {
        let mut state = healthy();
        for n in 1..=15 {
            let sample = Sample {
                monitor: LIVE.monitor + n.min(7),
                tx: LIVE.tx + if n >= 8 { 5 } else { 0 },
                ..LIVE
            };
            assert_eq!(state.stalled(Some(sample), false), n == 15);
        }
    }

    #[test]
    fn failures_spanning_the_eighth_check_share_one_window() {
        let mut state = healthy();
        for n in 1u32..=10 {
            let sample = Sample {
                failed: Some(n.saturating_sub(7)),
                ..LIVE
            };
            assert_eq!(state.stalled(Some(sample), false), n == 10);
        }
    }

    #[test]
    fn counter_resets_are_detected_even_above_the_original_baseline() {
        let old = Sample {
            tx: 345,
            failed: Some(16),
            ..LIVE
        };
        for reset in [
            Sample {
                tx: 310,
                failed: Some(4),
                ..LIVE
            },
            // A roam on the same channel need not make any counter go down.
            Sample {
                peer: [2, 2, 3, 4, 5, 6],
                ..old
            },
        ] {
            let mut state = healthy();
            for _ in 0..7 {
                assert!(!state.stalled(Some(old), false));
            }
            for _ in 0..8 {
                assert!(!state.stalled(Some(reset), false));
            }
        }
    }

    #[test]
    fn idle_filtered_beacons_and_counter_resets_do_not_stop_play() {
        let mut state = healthy();
        for _ in 0..12 {
            assert!(!state.stalled(Some(LIVE), false));
        }
        for reset in [
            None,
            Some(Sample {
                rx: 0,
                tx: 0,
                beacons: Some(0),
                ..LIVE
            }),
        ] {
            assert!(!state.stalled(reset, false));
            for tx in 0..20 {
                assert!(!state.stalled(
                    Some(Sample {
                        tx,
                        beacons: None,
                        ..LIVE
                    }),
                    false
                ));
            }
        }
    }

    #[test]
    fn filtered_beacons_need_independent_tx_failures() {
        let mut state = Progress::default();
        for n in 0..=8 {
            let sample = Sample {
                tx: LIVE.tx + n,
                failed: Some(n),
                beacons: None,
                ..LIVE
            };
            assert_eq!(state.stalled(Some(sample), false), n == 8);
        }
    }

    #[test]
    fn missing_beacon_counter_warns_without_ending_the_session() {
        let mut state = Progress::default();
        let mut sample = Sample {
            beacons: None,
            ..LIVE
        };
        for n in 0u32..=16 {
            sample.tx = LIVE.tx + n;
            assert!(!state.stalled(Some(sample), false));
            assert_eq!(state.suspect, n >= 8);
        }
        sample.monitor += 1;
        assert!(!state.stalled(Some(sample), false));
        assert!(!state.suspect);
    }

    const SILENT: Sample = Sample {
        monitor: 0,
        beacons: None,
        failed: None,
        ..LIVE
    };

    #[test]
    fn a_preexisting_stale_association_needs_new_tx_and_no_reception() {
        let stuck = Sample {
            tx: LIVE.tx + MIN_TX,
            ..LIVE
        };
        assert!(still_silent(LIVE, stuck));
        for sample in [
            LIVE,
            Sample { tx: 0, ..stuck },
            Sample {
                rx: LIVE.rx + 1,
                ..stuck
            },
            Sample {
                beacons: Some(1201),
                ..stuck
            },
            Sample {
                peer: [6; 6],
                ..stuck
            },
        ] {
            assert!(!still_silent(LIVE, sample));
        }
    }

    fn with_cache() -> (Progress, Sample) {
        let mut state = Progress::default();
        let mut sample = SILENT;
        for n in 0..=3 {
            sample.monitor += 1;
            assert!(!state.observe(Some(sample), false, |peer| {
                assert!(n == 1 || n == 2, "no cache dump during normal play");
                assert_eq!(peer, &sample.peer);
                Some(85)
            }));
        }
        assert!(state.cache == BeaconCache::Updating);
        (state, sample)
    }

    #[test]
    fn stale_associated_beacons_cover_a_freeze_without_tx_failures() {
        for (tx, timeout, age, expected) in [
            // MT7922 on 149 with an idle Series controller and P2P-GO.
            (3, true, Some(8886), true),
            (58, false, Some(8100), true),
            (0, true, Some(8000), true),
            (0, false, Some(8100), false),
            (58, false, None, false),
            (58, false, Some(7999), false),
            (58, false, Some(63), false),
        ] {
            let (mut state, mut sample) = with_cache();
            sample.tx += tx;
            for n in 1..=CHECKS {
                let stalled = state.observe(Some(sample), timeout && n == 2, |_| age);
                assert_eq!(stalled, n == CHECKS && expected);
            }
        }
    }

    #[test]
    fn a_stale_or_unrelated_scan_is_insufficient_to_stop_sharing() {
        // After a same-channel MT7922 reconnect the associated BSS entry
        // aged for minutes while the monitor and station still received.
        let (mut state, mut sample) = with_cache();
        for tick in 1..=300 {
            sample.monitor += 1;
            sample.tx += 1;
            if tick % 10 == 0 {
                sample.rx += 1;
            }
            assert!(!state.observe(Some(sample), false, |_| Some(tick * 1000)));
            assert!(state.frozen.is_none());
        }
        for reset in [
            None,
            Some(Sample {
                peer: [4; 6],
                ..SILENT
            }),
            Some(SILENT),
        ] {
            let (mut state, mut sample) = with_cache();
            assert!(!state.observe(reset, false, |_| None));
            sample = reset.unwrap_or(sample);
            for _ in 0..=CHECKS {
                sample.tx += 3;
                assert!(!state.observe(Some(sample), false, |_| Some(10_000)));
            }
        }
        for initial in [None, Some(4000)] {
            let mut state = Progress::default();
            let mut sample = SILENT;
            for _ in 0..4 {
                sample.monitor += 1;
                assert!(!state.observe(Some(sample), false, |_| initial));
            }
            for _ in 0..=CHECKS {
                sample.tx += 3;
                assert!(!state.observe(Some(sample), false, |_| Some(10_000)));
            }
        }
    }

    #[test]
    fn a_monitor_silent_since_start_needs_two_independent_tx_windows() {
        for (first, second) in [(3, 3), (2, 3), (3, 2), (8, 0), (0, 8)] {
            let mut state = Progress::default();
            for n in 0..=16 {
                let tx = LIVE.tx + first * n.min(8) / 8 + second * n.saturating_sub(8) / 8;
                let stalled = state.stalled(Some(Sample { tx, ..SILENT }), false);
                assert_eq!(stalled, n == 16 && first >= 3 && second >= 3);
            }
        }
    }

    #[test]
    fn a_silent_monitor_cannot_carry_evidence_across_recovery_or_reset() {
        for resume in [
            Sample {
                rx: LIVE.rx + 1,
                ..SILENT
            },
            Sample {
                peer: [3; 6],
                ..SILENT
            },
            Sample {
                beacons: Some(1),
                ..SILENT
            },
            Sample {
                monitor: 1,
                ..SILENT
            },
        ] {
            let mut state = Progress::default();
            for n in 0..=16 {
                let mut sample = if n < 12 { SILENT } else { resume };
                sample.tx += n;
                assert!(!state.stalled(Some(sample), false));
            }
            assert!(!state.suspect);
            if resume.beacons.is_some() {
                // A newly available counter establishes a baseline.
                // Only a subsequent increase demonstrates reception.
                assert!(state.frozen.is_some());
                assert!(!state.stalled(
                    Some(Sample {
                        tx: resume.tx + 17,
                        beacons: Some(2),
                        ..resume
                    }),
                    false
                ));
            }
            assert!(state.frozen.is_none());
        }
    }

    #[test]
    fn a_warning_suppresses_return_only_while_both_receivers_are_frozen() {
        let mut state = Progress::default();
        assert!(!state.stalled(Some(LIVE), false));
        let mut silent = Sample {
            tx: LIVE.tx + 3,
            ..LIVE
        };
        for n in 1..=16 {
            assert!(!state.stalled(Some(silent), false));
            assert_eq!(state.frozen.is_some(), n >= 8);
        }
        silent.monitor += 1;
        assert!(!state.stalled(Some(silent), false));
        assert!(state.frozen.is_none());

        let mut state = healthy();
        for _ in 1..=8 {
            silent.monitor += 1;
            assert!(!state.stalled(Some(silent), false));
        }
        assert!(state.suspect);
        assert!(state.frozen.is_none());
    }

    #[test]
    fn a_receive_warning_survives_telemetry_gaps_until_recovery() {
        let silent = Sample {
            tx: LIVE.tx + MIN_TX,
            ..LIVE
        };
        for resumed in [
            Sample {
                rx: silent.rx + 1,
                ..silent
            },
            Sample {
                monitor: silent.monitor + 1,
                ..silent
            },
            Sample {
                beacons: Some(1201),
                ..silent
            },
            Sample {
                peer: [3; 6],
                ..silent
            },
        ] {
            let mut state = Progress::default();
            assert!(!state.stalled(Some(LIVE), false));
            for _ in 0..CHECKS {
                assert!(!state.stalled(Some(silent), false));
            }
            for sample in [
                None,
                None,
                Some(Sample {
                    beacons: None,
                    ..silent
                }),
            ] {
                assert!(!state.stalled(sample, false));
                assert!(state.frozen.is_some());
            }
            assert!(!state.stalled(Some(resumed), false));
            assert!(state.frozen.is_none());
        }
    }

    #[test]
    fn reset_receive_counters_need_new_progress_before_a_return_roam() {
        let mut state = Progress::default();
        let mut sample = Sample {
            beacons: None,
            ..LIVE
        };
        assert!(!state.stalled(Some(sample), false));
        sample.tx += MIN_TX;
        for _ in 0..CHECKS {
            assert!(!state.stalled(Some(sample), false));
        }
        sample.rx = 0;
        sample.monitor = 0;
        assert!(!state.stalled(Some(sample), false));
        assert!(state.frozen.is_some());
        sample.rx = 1;
        assert!(!state.stalled(Some(sample), false));
        assert!(state.frozen.is_none());
    }

    #[test]
    fn a_reset_to_zero_is_not_a_monitor_that_never_received() {
        let mut state = Progress::default();
        assert!(!state.stalled(Some(LIVE), false));
        for n in 0..=20 {
            let sample = Sample {
                monitor: 0,
                tx: LIVE.tx + n,
                ..LIVE
            };
            assert!(!state.stalled(Some(sample), false));
        }
    }

    #[test]
    fn loss_of_controller_and_station_reception_with_no_beacon_counter() {
        let mut state = Progress::default();
        let mut sample = Sample {
            beacons: None,
            ..LIVE
        };
        for n in 0..=8 {
            sample.tx = LIVE.tx + 58 * n / 8;
            assert_eq!(state.stalled(Some(sample), n == 2), n == 8);
        }
    }

    #[test]
    fn delayed_station_traffic_can_confirm_a_frozen_active_monitor() {
        // The last controller timed out 16 seconds before the station
        // transmitted enough packets to evaluate its silent receive path.
        let mut state = Progress::default();
        let sample = Sample {
            beacons: None,
            ..LIVE
        };
        assert!(!state.stalled(Some(sample), false));
        let frozen = Sample {
            monitor: sample.monitor + 120,
            ..sample
        };
        for n in 0u32..=18 {
            let tx = LIVE.tx + n.saturating_sub(15);
            assert_eq!(
                state.stalled(Some(Sample { tx, ..frozen }), n == 2),
                n == 18
            );
        }
    }

    #[test]
    fn controller_timeouts_only_count_during_the_same_receive_gap() {
        let sample = Sample {
            beacons: None,
            ..LIVE
        };
        let active = Sample {
            monitor: sample.monitor - 120,
            ..sample
        };
        for reset in [
            None,
            Some(Sample {
                monitor: sample.monitor + 1,
                ..sample
            }),
            Some(Sample {
                rx: sample.rx + 1,
                ..sample
            }),
            Some(Sample {
                peer: [3; 6],
                ..sample
            }),
            Some(Sample { tx: 1, ..sample }),
        ] {
            let mut state = Progress::default();
            assert!(!state.stalled(Some(active), false));
            assert!(!state.stalled(Some(sample), false));
            assert!(!state.stalled(Some(sample), true));
            assert!(!state.stalled(reset, false));
            let mut now = reset.unwrap_or(sample);
            for _ in 0..10 {
                now.tx += 2;
                assert!(!state.stalled(Some(now), false));
            }
        }
        // Without a measured monitor increase the shorter limit still applies.
        for (initial, delay) in [(sample, 8), (active, 30)] {
            let mut state = Progress::default();
            assert!(!state.stalled(Some(initial), false));
            for n in 0u32..=delay + 8 {
                let tx = LIVE.tx + n.saturating_sub(delay);
                assert!(!state.stalled(Some(Sample { tx, ..sample }), n == 2));
            }
        }
    }

    #[test]
    fn occasional_traffic_over_a_long_idle_does_not_accumulate() {
        let mut state = healthy();
        for n in 1..=80 {
            assert!(!state.stalled(
                Some(Sample {
                    tx: LIVE.tx + n / 4,
                    ..LIVE
                }),
                false
            ));
            assert!(!state.suspect);
        }
    }

    #[test]
    fn station_stats_use_the_selected_interface_and_native_widths() {
        let mut info = Attributes::default();
        info.number(RX_PACKETS, 3322);
        info.number(TX_PACKETS, 291);
        info.put(BEACON_RX, &u64::MAX.to_ne_bytes());
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, 9);
        attrs.put(MAC, &LIVE.peer);
        assert!(Sample::parse(attrs.bytes(), 9, 64).is_none());
        attrs.put(STA_INFO, info.bytes());
        assert!(Sample::parse(attrs.bytes(), 10, 64).is_none());
        let sample = Sample::parse(attrs.bytes(), 9, 64).unwrap();
        assert_eq!((sample.rx, sample.tx, sample.monitor), (3322, 291, 64));
        assert_eq!(sample.failed, None);
        assert_eq!(sample.beacons, Some(u64::MAX));
        // A dump can include additional peers. Never attribute one peer's
        // reception or failures to the whole station.
        attrs.put(STA_INFO, info.bytes());
        assert!(Sample::parse(attrs.bytes(), 9, 64).is_none());
    }
}
