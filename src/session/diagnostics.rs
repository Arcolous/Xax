// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Passive measurements only. Neither timeouts nor slot selection depend on these records.
use super::{Client, MAX_SLOTS, Mac};
use crate::status::{self, HEALTH_SAMPLES};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

pub(super) const HEALTH_PERIOD: Duration = Duration::from_secs(5);

pub(super) fn hz(count: u64, window: Duration) -> f64 {
    (count as f64 * 10. / window.as_secs_f64()).round() / 10.
}

pub(super) fn ms(now: Instant, then: Instant) -> u64 {
    now.saturating_duration_since(then).as_millis() as u64
}

#[derive(Default)]
struct Reports {
    first: Option<Instant>,
    last: Option<Instant>,
    count: u64,
    mismatch: Option<status::InputSizeMismatch>,
    interval: Option<u64>,
    longest: Option<u64>,
}

const DELAY_SAMPLES: usize = 256;

#[derive(Default)]
struct Window {
    start: Option<Instant>,
    reports_at_start: u64,
    max_gap: Option<u64>,
    max_delay: Option<u64>,
}

pub(super) struct Reception {
    current: Option<Instant>,
    last: Option<Instant>,
    packets: u64,
    reports: Reports,
    window: Window,
    delays: VecDeque<u64>,
    wifi: Option<Box<super::wifi::polling::Meter>>,
    // Store only the latest valid sample in each second of the association.
    signal: VecDeque<(Instant, i8)>,
}

impl Default for Reception {
    fn default() -> Self {
        Self {
            current: None,
            last: None,
            packets: 0,
            reports: Reports::default(),
            window: Window::default(),
            delays: VecDeque::with_capacity(DELAY_SAMPLES),
            wifi: None,
            signal: VecDeque::with_capacity(8),
        }
    }
}

impl Reception {
    pub fn report_count(&self) -> u64 {
        self.reports.count
    }

    pub(super) fn last_report(&self) -> Option<Instant> {
        self.reports.last
    }

    // The simulated radio advances a virtual clock between packet reads.
    // The gamepad write itself uses the system clock.
    #[cfg(test)]
    pub(super) fn set_test_report_time(&mut self, at: Instant) {
        assert!(self.reports.last.replace(at).is_some());
    }

    pub fn rejected_size(&mut self, advertised: usize, received: usize) {
        let mismatch = self.reports.mismatch.get_or_insert_with(|| {
            // A persistent mismatch can arrive on every wake. Log only
            // the first one, and keep a count and the latest sizes in status.
            super::wifi::diagnose::input_size(advertised, received);
            status::InputSizeMismatch {
                count: 0,
                advertised,
                received,
            }
        });
        mismatch.count += 1;
        mismatch.received = received;
        mismatch.advertised = advertised;
    }

    pub fn sample_wifi(&mut self, now: Instant, audio: status::AudioDelivery) {
        let meter = self.wifi.get_or_insert_default();
        meter.audio = audio;
        meter.sample(now, self.reports.count);
    }

    pub fn wake(&mut self, at: Instant) {
        if let Some(meter) = &mut self.wifi {
            meter.wake(at);
        }
    }

    pub fn received(&mut self, associated: Instant, now: Instant, dbm: Option<i8>) {
        self.wake(now);
        // The two USB readers can enqueue packets in a different order from
        // their timestamps. Time this report from its own read, but keep the
        // newest packet and signal for the connection summary.
        self.current = Some(now);
        self.last = self.last.max(self.current);
        self.packets += 1;
        let Some(dbm) = dbm else { return };
        let second = |t: Instant| t.saturating_duration_since(associated).as_secs();
        if let Some(last) = self.signal.back_mut() {
            if now < last.0 {
                return;
            }
            if second(last.0) == second(now) {
                *last = (now, dbm);
                return;
            }
        }
        if self.signal.len() == 8 {
            self.signal.pop_front();
        }
        self.signal.push_back((now, dbm));
    }

    pub fn dbm(&self) -> Option<i8> {
        self.signal.back().map(|&(_, dbm)| dbm)
    }

    pub fn recent_dbm(&self, now: Instant, max_age: Duration) -> Option<i8> {
        let &(at, dbm) = self.signal.back()?;
        (now.checked_duration_since(at)? < max_age).then_some(dbm)
    }

    pub fn rates(&self, now: Instant) -> Option<super::snapshot::Rates> {
        let (_, wake, input) = self.wifi.as_ref()?.rates(now, self.reports.count)?;
        Some(super::snapshot::Rates {
            wake_hz: wake.round() as u32,
            input_hz: input.round() as u32,
        })
    }

    pub fn delivered(&mut self, now: Instant) {
        let reports = &mut self.reports;
        if let Some(last) = reports.last.replace(now) {
            reports.interval = Some(now.saturating_duration_since(last).as_micros() as u64);
            reports.longest = reports.longest.max(reports.interval);
            self.window.max_gap = self.window.max_gap.max(reports.interval);
        } else {
            reports.first = Some(now);
        }
        reports.count += 1;
        // All frames in a USB packet share the reader's timestamp. Include
        // queue time even if this packet was waiting behind a slow USB write.
        if let Some(read) = self.current {
            if self.delays.len() == DELAY_SAMPLES {
                self.delays.pop_front();
            }
            let delay = now.saturating_duration_since(read).as_micros() as u64;
            self.delays.push_back(delay);
            self.window.max_delay = self.window.max_delay.max(Some(delay));
        }
    }

    // Track peaks as reports arrive. The live percentile rings can turn over
    // several times during one history window.
    fn finish_window(&mut self, now: Instant, channel: u8) -> Option<status::HealthSample> {
        let next = Window {
            start: Some(now),
            reports_at_start: self.reports.count,
            ..Window::default()
        };
        let window = std::mem::replace(&mut self.window, next);
        let wifi = self.wifi.as_mut().map(|meter| meter.finish_window());
        let start = window.start?;
        let elapsed = now.saturating_duration_since(start);
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        Some(status::HealthSample {
            ms_ago: 0,
            window_ms: ms(now, start),
            channel,
            signal_dbm: self
                .signal
                .back()
                .filter(|(at, _)| *at > start)
                .map(|&(_, dbm)| dbm),
            report_hz: hz(self.reports.count - window.reports_at_start, elapsed),
            max_report_interval_us: window.max_gap,
            max_driver_delay_us: window.max_delay,
            wake_hz: wifi.map(|(count, _)| hz(count, elapsed)),
            max_wake_interval_us: wifi.and_then(|(_, gap)| gap),
        })
    }

    fn driver_delay(&self) -> Option<status::DriverDelay> {
        let samples = self.delays.len();
        if samples == 0 {
            return None;
        }
        // Calculate nearest-rank percentiles only when a snapshot is requested.
        let mut sorted: Vec<_> = self.delays.iter().copied().collect();
        sorted.sort_unstable();
        Some(status::DriverDelay {
            samples,
            p50_us: sorted[(samples - 1) / 2],
            p95_us: sorted[(95 * samples).div_ceil(100) - 1],
            max_us: sorted[samples - 1],
        })
    }
}

struct Loss {
    at: Instant,
    slot: u8,
    channel: u8,
    reason: &'static str,
    signal: Option<(Instant, i8)>,
    packet: Option<Instant>,
    report: Option<Instant>,
    wifi_polling: Option<status::WifiPolling>,
}

#[derive(Default)]
pub(super) struct History {
    recent: VecDeque<Loss>,
    pub(super) health: VecDeque<(Instant, status::HealthSample)>,
    connected: bool,
    reconnects: u64,
    last_reconnect: Option<status::Recovery>,
    // Failed handshakes during an outage must not move its starting point.
    lost: Option<Instant>,
    first_association: Option<Instant>,
    previous_report: Option<Instant>,
}

impl History {
    fn ready(&mut self, now: Instant) {
        self.connected = true;
        if let (Some(lost), Some(associated)) = (self.lost.take(), self.first_association.take()) {
            self.reconnects += 1;
            self.last_reconnect = Some(status::Recovery {
                association_ms: ms(associated, lost),
                ready_ms: ms(now, lost),
                input_gap_ms: None,
            });
        }
    }

    fn snapshot(&self, now: Instant) -> status::History {
        status::History {
            reconnects: self.reconnects,
            last_reconnect: self.last_reconnect,
            recent_disconnects: self
                .recent
                .iter()
                .map(|loss| status::Disconnect {
                    slot: loss.slot,
                    channel: Some(loss.channel),
                    ms_ago: ms(now, loss.at),
                    reason: loss.reason.into(),
                    signal_dbm: loss.signal.map(|(_, dbm)| dbm),
                    signal_age_ms: loss.signal.map(|(at, _)| ms(loss.at, at)),
                    packet_age_ms: loss.packet.map(|at| ms(loss.at, at)),
                    report_age_ms: loss.report.map(|at| ms(loss.at, at)),
                    wifi_polling: loss.wifi_polling,
                })
                .collect(),
            health_history: self
                .health
                .iter()
                .map(|&(at, sample)| status::HealthSample {
                    ms_ago: ms(now, at),
                    ..sample
                })
                .collect(),
        }
    }
}

impl Client {
    pub(super) fn sample_health(
        &mut self,
        now: Instant,
        channel: u8,
    ) -> Option<status::HealthSample> {
        if !self.history.connected
            || self
                .rx_stats
                .window
                .start
                .is_some_and(|start| now.saturating_duration_since(start) < HEALTH_PERIOD)
        {
            return None;
        }
        self.record_health(now, channel)
    }

    fn record_health(&mut self, now: Instant, channel: u8) -> Option<status::HealthSample> {
        let sample = self.rx_stats.finish_window(now, channel)?;
        let health = &mut self.history.health;
        if health.len() == HEALTH_SAMPLES {
            health.pop_back();
        }
        health.push_front((now, sample));
        Some(sample)
    }

    pub(super) fn observe_recovery(&mut self) {
        if !self.history.connected && self.connected() {
            self.history.ready(Instant::now());
        }
        // Protected discovery and the first report may share a packet.
        if let Some(previous) = self.history.previous_report
            && self.history.connected
            && let Some(first) = self.rx_stats.reports.first
            && let Some(recovery) = &mut self.history.last_reconnect
        {
            recovery.input_gap_ms = Some(ms(first, previous));
            self.history.previous_report = None;
        }
    }

    pub(super) fn wireless(&self, now: Instant) -> status::Wireless {
        let reports = &self.rx_stats.reports;
        status::Wireless {
            packets: self.rx_stats.packets,
            last_packet_ms_ago: self.rx_stats.last.map(|at| ms(now, at)),
            signal_history: self
                .rx_stats
                .signal
                .iter()
                .map(|&(at, dbm)| status::SignalSample {
                    ms_ago: ms(now, at),
                    dbm,
                })
                .collect(),
            input_reports: reports.count,
            input_size_mismatch: reports.mismatch,
            last_report_ms_ago: reports.last.map(|at| ms(now, at)),
            report_interval_us: reports.interval,
            max_report_interval_us: reports.longest,
            driver_delay: self.rx_stats.driver_delay(),
            dropped_audio_periods: self.rx_stats.wifi.as_ref().map(|m| m.audio.dropped()),
            audio_delivery: self
                .rx_stats
                .wifi
                .as_ref()
                .map(|m| m.audio)
                .filter(|a| a.submitted != 0 || a.dropped() != 0),
            wifi_polling: self
                .rx_stats
                .wifi
                .as_ref()
                .and_then(|m| m.snapshot(now, reports.count)),
            history: self.history.snapshot(now),
        }
    }
}

// Keep history independent of the short-lived neutral uinput handles in Reconnects.
#[derive(Default)]
pub(super) struct Archive(VecDeque<Archived>);

struct Archived {
    mac: Mac,
    visible_slot: Option<u8>,
    history: History,
}

impl Archive {
    pub fn take(&mut self, mac: Mac) -> Option<History> {
        let i = self.0.iter().position(|peer| peer.mac == mac)?;
        self.0.remove(i).map(|peer| peer.history)
    }

    pub fn associate(&mut self, slot: u8, mac: Mac, now: Instant) -> History {
        // Keep a displaced peer's history by identity only, even after the slot empties.
        for peer in &mut self.0 {
            if peer.visible_slot == Some(slot) {
                peer.visible_slot = None;
            }
        }
        let mut history = self.take(mac).unwrap_or_default();
        if history.lost.is_some() {
            history.first_association.get_or_insert(now);
        }
        history
    }

    pub fn store(
        &mut self,
        slot: u8,
        mut client: Client,
        channel: u8,
        reason: &'static str,
        now: Instant,
    ) {
        // Retain the last partial window as well, including short connections.
        if client.history.connected {
            client.record_health(now, channel);
        }
        let report = client.rx_stats.reports.last;
        let mut history = client.history;
        if std::mem::take(&mut history.connected) {
            history.lost = Some(now);
            history.previous_report = report.or(history.previous_report);
        }
        if history.recent.len() == 6 {
            history.recent.pop_back();
        }
        history.recent.push_front(Loss {
            at: now,
            slot,
            channel,
            reason,
            report,
            signal: client.rx_stats.signal.back().copied(),
            packet: client.rx_stats.last,
            wifi_polling: client
                .rx_stats
                .wifi
                .as_ref()
                .and_then(|m| m.before_loss(client.rx_stats.reports.count)),
        });
        if self.0.len() == usize::from(MAX_SLOTS) {
            self.0.pop_back();
        }
        self.0.push_front(Archived {
            mac: client.mac,
            visible_slot: Some(slot),
            history,
        });
    }

    pub fn offline(&self, now: Instant) -> Vec<status::Offline> {
        self.0
            .iter()
            .filter_map(|peer| {
                Some(status::Offline {
                    slot: peer.visible_slot?,
                    history: peer.history.snapshot(now),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Link;
    use std::time::Duration;

    #[test]
    fn health_windows_measure_elapsed_time_and_keep_peaks_after_the_live_ring_turns_over() {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        client.sample_health(start, 36);
        client.history.ready(at(100));
        client.sample_health(at(100), 36);
        client.rx_stats.received(start, at(101), Some(-72));
        client.rx_stats.delivered(at(104));
        for i in 0..299 {
            let read = at(200 + i * 8);
            client.rx_stats.received(start, read, Some(-58));
            client.rx_stats.delivered(read + Duration::from_micros(30));
        }
        client.sample_health(at(5099), 36);
        assert!(client.wireless(at(5100)).history.health_history.is_empty());
        client.sample_health(at(6100), 36);
        client.sample_health(at(11100), 36);
        let view = client.wireless(at(11200));
        let [idle, active] = view.history.health_history.as_slice() else {
            panic!("expected two completed windows");
        };
        assert_eq!(
            (active.ms_ago, active.window_ms, active.channel),
            (5100, 6000, 36)
        );
        assert_eq!((active.signal_dbm, active.report_hz), (Some(-58), 50.));
        assert_eq!(active.max_report_interval_us, Some(96_030));
        assert_eq!(active.max_driver_delay_us, Some(3000));
        assert_eq!(view.driver_delay.unwrap().max_us, 30);
        assert!(active.wake_hz.is_none() && active.max_wake_interval_us.is_none());
        assert_eq!(
            (idle.ms_ago, idle.window_ms, idle.report_hz),
            (100, 5000, 0.)
        );
        assert!(idle.max_report_interval_us.is_none() && idle.max_driver_delay_us.is_none());
        assert_eq!((idle.signal_dbm, client.rx_stats.dbm()), (None, Some(-58)));
    }

    #[test]
    fn health_follows_the_bond_across_slots_without_sampling_handshakes_or_outages() {
        let mut archive = Archive::default();
        let mac = [2; 6];
        let mut client = Client::new(mac, Link::Encrypted);
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        client.history.ready(start);
        for t in 0..=15 {
            client.sample_health(at(t * 5), 1);
        }
        client.rx_stats.received(start, at(76), Some(-45));
        client.rx_stats.delivered(at(76));
        archive.store(1, client, 1, "adapter reported link loss", at(77));
        let offline = archive.offline(at(79));
        let samples = &offline[0].history.health_history;
        assert_eq!(samples.len(), HEALTH_SAMPLES);
        assert_eq!((samples[0].window_ms, samples[0].ms_ago), (2000, 2000));
        assert_eq!(
            (samples[0].report_hz, samples[0].signal_dbm),
            (0.5, Some(-45))
        );
        assert_eq!(samples[HEALTH_SAMPLES - 1].ms_ago, 34_000);
        let other = archive.associate(1, [4; 6], at(80));
        assert!(other.health.is_empty());
        let mut retry = Client::new(mac, Link::open(at(90)));
        retry.history = archive.associate(2, mac, at(90));
        retry.sample_health(at(90), 6);
        retry.sample_health(at(96), 6);
        archive.store(2, retry, 6, "authentication timed out", at(97));
        let mut active = Client::new(mac, Link::Encrypted);
        active.history = archive.associate(3, mac, at(100));
        active.history.ready(at(101));
        active.sample_health(at(101), 44);
        active.rx_stats.delivered(at(102));
        active.sample_health(at(106), 44);
        let view = active.wireless(at(107));
        let samples = view.history.health_history;
        assert_eq!(samples.len(), HEALTH_SAMPLES);
        assert_eq!((samples[0].channel, samples[0].report_hz), (44, 0.2));
        assert!(samples[0].max_report_interval_us.is_none());
        assert_eq!((samples[1].channel, samples[1].ms_ago), (1, 30_000));
        assert_eq!(view.history.recent_disconnects[0].channel, Some(6));
        assert_eq!(view.history.recent_disconnects[1].channel, Some(1));
    }

    #[test]
    fn driver_delay_tracks_only_the_recent_delivery_window() {
        let mut rx = Reception::default();
        let start = Instant::now();
        rx.received(start, start, None);
        assert!(rx.driver_delay().is_none());
        rx.delivered(start + Duration::from_micros(5000));
        let first = rx.driver_delay().unwrap();
        assert_eq!(
            (first.samples, first.p50_us, first.p95_us, first.max_us),
            (1, 5000, 5000, 5000)
        );

        for n in 1..=256 {
            let read = start + Duration::from_millis(10 + n);
            rx.received(start, read, None);
            rx.delivered(read + Duration::from_micros(257 - n));
        }
        let recent = rx.driver_delay().unwrap();
        assert_eq!(recent.samples, 256);
        assert_eq!(
            (recent.p50_us, recent.p95_us, recent.max_us),
            (128, 244, 256)
        );
        assert_eq!(rx.reports.count, 257);
    }

    #[test]
    fn delayed_packet_uses_its_own_read_time_without_rewinding_signal() {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        client.rx_stats.received(start, at(1001), Some(-55));
        client.rx_stats.received(start, at(999), Some(-80));
        client.rx_stats.delivered(at(1003));
        let view = client.wireless(at(1004));
        assert_eq!(view.last_packet_ms_ago, Some(3));
        assert_eq!(view.signal_history.len(), 1);
        assert_eq!(view.signal_history[0].dbm, -55);
        assert_eq!(view.driver_delay.unwrap().p50_us, 4000);
    }

    #[test]
    fn packet_signal_and_report_clocks_are_independent() {
        let start = Instant::now();
        let at = |us| start + Duration::from_micros(us);
        let mut client = Client::new([2; 6], Link::Encrypted);
        let initial = client.wireless(start);
        assert!(initial.signal_history.is_empty() && initial.last_packet_ms_ago.is_none());
        assert!(initial.report_interval_us.is_none() && initial.last_report_ms_ago.is_none());
        for i in 0..10 {
            client
                .rx_stats
                .received(start, at(i * 1_000_000), Some(-80));
            client
                .rx_stats
                .received(start, at(i * 1_000_000 + 400_000), Some(-60 + i as i8));
        }
        client.rx_stats.received(start, at(11_000_000), None);
        for us in [9_000_000, 9_390_000, 9_398_250] {
            client.rx_stats.delivered(at(us));
        }
        let view = client.wireless(at(11_002_000));
        assert_eq!(view.last_packet_ms_ago, Some(2));
        assert_eq!(view.packets, 21);
        assert_eq!(view.signal_history.len(), 8);
        assert_eq!(view.signal_history[0].dbm, -58);
        assert_eq!(view.signal_history[7].dbm, -51);
        assert_eq!(view.signal_history[7].ms_ago, 1602);
        assert_eq!(view.input_reports, 3);
        assert_eq!(view.last_report_ms_ago, Some(1603));
        assert_eq!(view.report_interval_us, Some(8250));
        assert_eq!(view.max_report_interval_us, Some(390000));
    }

    #[test]
    fn recovery_follows_the_peer_through_slot_reuse_and_failed_handshakes() {
        let mac = [2; 6];
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut archive = Archive::default();
        let mut client = Client::new(mac, Link::Encrypted);
        client.history.ready(start);
        client.rx_stats.delivered(start);
        client.rx_stats.received(start, at(40), Some(-72));
        archive.store(1, client, 36, "adapter reported link loss", at(100));
        let offline = archive.offline(at(120));
        let loss = &offline[0].history.recent_disconnects[0];
        assert_eq!(loss.ms_ago, 20);
        assert_eq!(loss.signal_dbm, Some(-72));
        assert_eq!(loss.packet_age_ms, Some(60));
        assert_eq!(loss.report_age_ms, Some(100));
        let other = archive.associate(1, [4; 6], at(200));
        assert!(other.recent.is_empty() && archive.offline(at(210)).is_empty());

        let mut attempt = Client::new(mac, Link::Encrypted);
        attempt.history = archive.associate(3, mac, at(3700));
        archive.store(3, attempt, 1, "timed out waiting for metadata", at(6500));
        let mut active = Client::new(mac, Link::Encrypted);
        active.history = archive.associate(2, mac, at(7600));
        active.history.ready(at(10000));
        let view = active.wireless(at(10000));
        assert!(view.driver_delay.is_none());
        assert_eq!(view.history.reconnects, 1);
        assert_eq!(view.history.recent_disconnects[0].slot, 3);
        assert_eq!(view.history.recent_disconnects[1].slot, 1);
        let recovery = view.history.last_reconnect.unwrap();
        assert_eq!(recovery.association_ms, 3600);
        assert_eq!(recovery.ready_ms, 9900);
        assert_eq!(recovery.input_gap_ms, None);
        active.rx_stats.delivered(at(10200));
        active.rx_stats.delivered(at(10210));
        active.observe_recovery();
        active.observe_recovery();
        let view = active.wireless(at(10220));
        assert_eq!(view.history.reconnects, 1);
        assert_eq!(
            view.history.last_reconnect.unwrap().input_gap_ms,
            Some(10200)
        );
        assert_eq!(view.report_interval_us, Some(10000));
        assert_eq!(view.packets, 0);
        assert!(view.signal_history.is_empty());
    }

    #[test]
    fn history_limits_failed_attempts_and_archived_peers() {
        let now = Instant::now();
        let mut archive = Archive::default();
        for id in 1..=MAX_SLOTS + 1 {
            let mac = [id * 2; 6];
            for _ in 0..8 {
                let mut client = Client::new(mac, Link::open(now));
                client.history = archive.associate(1, mac, now);
                archive.store(1, client, 36, "timeout", now);
            }
        }
        assert_eq!(archive.0.len(), usize::from(MAX_SLOTS));
        assert!(archive.take([2; 6]).is_none());
        let offline = archive.offline(now);
        assert_eq!(offline.len(), 1);
        assert_eq!(offline[0].history.recent_disconnects.len(), 6);
        let mut history = archive.associate(1, [(MAX_SLOTS + 1) * 2; 6], now);
        history.ready(now);
        assert_eq!(history.reconnects, 0);
    }
}
