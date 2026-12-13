//! A shared radio can still report its channel after all reception stops.
//! Observe Linux's counters on the guard thread. Never probe the network,
//! interrupt scans or reset a user's Wi-Fi device.
use super::{Attributes, IFINDEX, Nl80211, get, number};
use std::{fs, path::PathBuf};

// linux/nl80211.h, including the nested station info attributes.
const GET_STATION: u8 = 17;
const STA_INFO: u16 = 21;
const RX_PACKETS: u16 = 9;
const TX_PACKETS: u16 = 10;
const TX_FAILED: u16 = 12;
const BEACON_RX: u16 = 29;

#[derive(Clone, Copy)]
struct Sample {
    monitor: u64,
    rx: u32,
    tx: u32,
    failed: Option<u32>,
    beacons: Option<u64>,
}

impl Sample {
    fn parse(data: &[u8], parent: u32, monitor: u64) -> Option<Self> {
        if number(data, IFINDEX)? != parent {
            return None;
        }
        let info = get(data, STA_INFO)?;
        Some(Self {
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

#[derive(Default)]
struct Progress {
    baseline: Option<Sample>,
    silent: u8,
    saw_beacons: bool,
    controller_timeout: bool,
    suspect: bool,
}

impl Progress {
    fn stalled(&mut self, sample: Option<Sample>, timed_out: bool) -> bool {
        let Some(now) = sample else {
            // Missing optional telemetry is never a reason to stop sharing.
            *self = Self::default();
            return false;
        };
        let Some(start) = self.baseline else {
            self.baseline = Some(now);
            return false;
        };
        let reset = now.rx < start.rx
            || now.tx < start.tx
            || now.beacons < start.beacons
            || now.monitor < start.monitor
            || now.failed < start.failed;
        if reset {
            self.saw_beacons = false;
        } else if let (Some(old), Some(new)) = (start.beacons, now.beacons)
            && new > old
        {
            self.saw_beacons = true;
        }
        if reset
            || now.monitor != start.monitor
            || now.rx != start.rx
            || now.beacons != start.beacons
        {
            self.baseline = Some(now);
            self.silent = 0;
            self.controller_timeout = false;
            self.suspect = false;
            return false;
        }
        // A controller normally times out two seconds into a receive gap.
        // Keep that evidence only while both receive paths stay silent.
        self.controller_timeout |= timed_out;
        self.silent += 1;
        if self.silent < 8 {
            return false;
        }
        // Do not accumulate a few unrelated transmissions over a long idle.
        self.baseline = Some(now);
        self.silent = 0;
        let failures =
            matches!((start.failed, now.failed), (Some(a), Some(b)) if b.saturating_sub(a) >= 3);
        let sending = now.tx - start.tx >= 3;
        let lost = std::mem::take(&mut self.controller_timeout);
        // Without independent evidence, outgoing traffic alone warrants
        // one warning per gap. Some cards filter beacons while idle.
        let stalled = failures || (sending && (self.saw_beacons || lost));
        self.suspect |= sending && !stalled;
        stalled
    }
}

pub(super) struct Watch {
    monitor: PathBuf,
    nl: Nl80211,
    progress: Progress,
}

impl Watch {
    pub fn new(name: &str) -> Option<Self> {
        Some(Self {
            monitor: PathBuf::from("/sys/class/net")
                .join(name)
                .join("statistics/rx_packets"),
            // A missing or late statistics reply must never invalidate a
            // subsequent channel check on the main guard socket.
            nl: Nl80211::open().ok()?,
            progress: Progress::default(),
        })
    }

    fn sample(&self, parent: u32) -> Option<Sample> {
        let monitor = fs::read_to_string(&self.monitor)
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, parent);
        let data = self.nl.dump(GET_STATION, &attrs).ok()?;
        Sample::parse(&data, parent, monitor)
    }

    pub fn stalled(&mut self, parent: u32, timed_out: bool) -> bool {
        let warned = self.progress.suspect;
        let stalled = self.progress.stalled(self.sample(parent), timed_out);
        if self.progress.suspect && !warned {
            eprintln!(
                "No new packets received on the Wi-Fi station or controller monitor for at least 8 seconds despite outgoing traffic. Check Wi-Fi connectivity."
            );
        }
        stalled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: Sample = Sample {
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
    fn controller_timeouts_only_count_during_the_same_receive_gap() {
        let sample = Sample {
            beacons: None,
            ..LIVE
        };
        for reset in [
            None,
            Some(Sample {
                monitor: LIVE.monitor + 1,
                ..sample
            }),
            Some(Sample {
                rx: LIVE.rx + 1,
                ..sample
            }),
        ] {
            let mut state = Progress::default();
            assert!(!state.stalled(Some(sample), false));
            assert!(!state.stalled(Some(sample), true));
            assert!(!state.stalled(reset, false));
            let mut now = reset.unwrap_or(sample);
            for _ in 0..10 {
                now.tx += 2;
                assert!(!state.stalled(Some(now), false));
            }
        }
        let mut state = Progress::default();
        for n in 0u32..=16 {
            let tx = LIVE.tx + n.saturating_sub(8);
            assert!(!state.stalled(Some(Sample { tx, ..sample }), n == 2));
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
        assert!(Sample::parse(attrs.bytes(), 9, 64).is_none());
        attrs.put(STA_INFO, info.bytes());
        assert!(Sample::parse(attrs.bytes(), 10, 64).is_none());
        let sample = Sample::parse(attrs.bytes(), 9, 64).unwrap();
        assert_eq!((sample.rx, sample.tx, sample.monitor), (3322, 291, 64));
        assert_eq!(sample.failed, None);
        assert_eq!(sample.beacons, Some(u64::MAX));
    }
}
