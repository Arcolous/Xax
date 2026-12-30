// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Bound discovery and monitor the second channel on the maintenance
//! tick. No scans, extra transmissions or changes to the audio queue.
use super::{Air, Duration, Instant, Score, Session, Wifi, io, meter};
use crate::{
    session::{
        MAX_SLOTS,
        wifi::{is_shared_fallback, passive::SplitOutcome, shared_fallback},
    },
    status::AudioDelivery,
};

// Recreating the controller network can cost several seconds of input.
// A full minute on the same station must predict a material improvement
// for four consecutive five-second windows on the *same* headset.
const WINDOWS: u8 = 4;
pub(super) const MARGIN: u16 = 300; // three percentage points
const DISCOVERY: Duration = Duration::from_secs(14);
const SETUP: Duration = Duration::from_secs(22);
const REJOIN: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(60);

struct Pending {
    slot: u8,
    measured: Instant,
    loss: u16,
    baseline: u16,
}

pub(in crate::session::wifi) struct SplitWatch {
    started: Instant,
    retry_until: Instant,
    attempted: bool,
    joined: bool,
    shared: Option<(Score, Duration)>,
    worse: [u8; MAX_SLOTS as usize],
    meter: meter::Meter,
    measured: Instant,
    rating: Option<SplitOutcome>,
    disconnected: bool,
    pending: Option<Pending>,
    idle_since: Option<Instant>,
}

impl SplitWatch {
    pub(in crate::session::wifi) fn new(
        started: Instant,
        shared: Option<(Score, Duration)>,
    ) -> Box<Self> {
        Box::new(Self {
            started,
            retry_until: started + DISCOVERY,
            attempted: false,
            joined: false,
            shared,
            worse: [0; MAX_SLOTS as usize],
            meter: meter::Meter::default(),
            measured: started,
            rating: None,
            disconnected: false,
            pending: None,
            idle_since: None,
        })
    }

    fn attempt(&mut self, at: Instant) {
        self.attempted = true;
        self.retry_until = self.retry_until.max(at + REJOIN).min(self.started + SETUP);
    }

    fn progress(&mut self, now: Instant, setup: Option<Instant>, ready: bool) -> io::Result<()> {
        self.joined |= ready;
        if self.joined && !ready {
            self.disconnected = true;
            return Err(shared_fallback("controller disconnected"));
        }
        // A saved controller can disappear for four seconds between
        // attempts. Don't revert to the empty-channel deadline in that
        // gap. A late retry gets the same eight seconds to finish, but
        // repeated associations cannot keep the trial alive indefinitely.
        let limit = self.started + SETUP;
        let deadline = if let Some(at) = setup.filter(|at| *at < limit) {
            self.attempt(now);
            limit.max(at + (SETUP - DISCOVERY))
        } else {
            self.retry_until
        };
        if !ready && now >= deadline {
            return Err(shared_fallback("no saved controller completed setup"));
        }
        Ok(())
    }

    pub(in crate::session::wifi) fn outcome(
        &self,
        result: &io::Result<()>,
    ) -> Option<SplitOutcome> {
        match result {
            Err(e) if is_shared_fallback(e) && !self.disconnected => Some(if self.joined {
                SplitOutcome::Poor
            } else if self.attempted {
                SplitOutcome::SetupFailed
            } else {
                SplitOutcome::Empty
            }),
            Ok(()) => self.latest_rating(),
            Err(e) if is_shared_fallback(e) && self.disconnected => self.latest_rating(),
            _ => None,
        }
    }

    fn latest_rating(&self) -> Option<SplitOutcome> {
        if self.pending.is_some() {
            Some(SplitOutcome::Poor)
        } else {
            self.rating
        }
    }

    fn sample(
        &mut self,
        now: Instant,
        streams: impl Iterator<Item = (u8, Instant, AudioDelivery)>,
    ) {
        let shared = self
            .shared
            .filter(|&(_, ttl)| now.saturating_duration_since(self.started) < ttl);
        // Only valid, continuous windows carry a streak forward. Missing
        // slots, new associations, pauses and resets all start from zero.
        let mut next = [0; MAX_SLOTS as usize];
        if shared.is_none() {
            self.pending = None;
        }
        let score = self.meter.sample_with(streams, |i, counts| {
            self.idle_since = None;
            let Some((baseline, _)) = shared else { return };
            let slot = i as u8 + 1;
            let loss = counts.comparable_loss(baseline);
            if loss >= baseline.loss + MARGIN.max(baseline.loss / 2) {
                next[i] = self.worse[i].saturating_add(1);
                if next[i] >= WINDOWS {
                    self.pending = Some(Pending {
                        slot,
                        measured: now,
                        loss,
                        baseline: baseline.loss,
                    });
                }
            } else if self.pending.as_ref().is_some_and(|p| p.slot == slot) {
                // Playback recovered before the players took a break.
                self.pending = None;
            }
        });
        self.worse = next;
        if let Some(score) = score {
            self.rating = Some(if score.loss <= super::CLEAN {
                SplitOutcome::Clean
            } else {
                SplitOutcome::Measured(score.loss)
            });
        }
    }

    // Switching restarts the group owner and takes every player offline.
    // Only count time when all links are healthy and demonstrably at rest.
    // Unknown accessories and controls without a neutral state wait for off.
    fn idle<T: Air>(session: &Session<'_, Wifi<T>>, since: Instant, now: Instant) -> bool {
        session.r.peers.len() == session.clients.0.len()
            && session.clients.0.iter().all(|(slot, c)| {
                c.input_ready()
                    && c.retirement().is_none()
                    && c.last_association <= since
                    && session.r.peers.get(slot).is_some_and(|peer| {
                        peer.mac == c.mac
                            && !peer.setup
                            && now.saturating_duration_since(peer.last_seen)
                                < Duration::from_millis(1500)
                    })
                    && c.endpoints[&0]
                        .pad
                        .as_ref()
                        .is_some_and(|pad| pad.idle_for_handoff(since))
                    && c.endpoints.range(1..).all(|(_, ep)| {
                        ep.detached
                            || (ep.hid.is_none()
                                && ep.pad.is_none()
                                && ep.audio.as_ref().is_some_and(|audio| audio.paused()))
                    })
            })
    }

    pub(in crate::session::wifi) fn check<T: Air>(
        &mut self,
        session: &Session<'_, Wifi<T>>,
        now: Instant,
    ) -> io::Result<()> {
        if session.r.stopping
            || session.pair.opened_at.is_some()
            || session.pair.candidate.is_some()
            || session.pair.retry_beacon.is_some()
        {
            self.meter = meter::Meter::default();
            self.worse.fill(0);
            self.measured = now;
            self.pending = None;
            self.idle_since = None;
            return Ok(());
        }
        let mut ready = false;
        let mut setup = None;
        for (&slot, client) in &session.clients.0 {
            let Some(peer) = session.r.peers.get(&slot) else {
                continue;
            };
            if client.retirement().is_some() || peer.mac != client.mac {
                continue;
            }
            if !client.connected() {
                if !self.joined && session.bonds.paired().contains_key(&peer.mac) {
                    setup = setup.max(Some(client.associated));
                }
                continue;
            }
            ready = true;
        }
        // A silent controller gets normal per-peer timeout and reconnect
        // handling. Never restart the whole radio to recover one player.
        let busy = session.r.stations.installing()
            || !session.r.stations.power_offs.is_empty()
            || session
                .reconnects
                .0
                .iter()
                .any(|p| p.pad.as_ref().is_some_and(|pad| now < pad.until));
        if self.joined
            && !ready
            && (busy || !session.clients.0.is_empty() || !session.r.peers.is_empty())
        {
            self.idle_since = None;
            return Ok(());
        }
        // The Xbox One sometimes leaves in 2 ms, well before the next
        // 100 ms check. Anchor the gap to the event, never to this tick.
        if !self.joined
            && let Some(at) = session.r.split_setup_departure
        {
            self.attempt(at);
        }
        self.progress(now, setup, ready)?;
        if self.pending.as_ref().is_some_and(|p| {
            session
                .clients
                .0
                .get(&p.slot)
                .is_none_or(|c| c.associated > p.measured)
                || self
                    .shared
                    .is_none_or(|(_, ttl)| now.saturating_duration_since(self.started) >= ttl)
        }) {
            self.pending = None;
        }
        if now.saturating_duration_since(self.measured) >= super::HEALTH_PERIOD {
            let previous = self.measured;
            self.measured = now;
            let streams = session.clients.0.iter().filter_map(|(&slot, client)| {
                let peer = session.r.peers.get(&slot)?;
                if !client.gamepad_ready()
                    || client.retirement().is_some()
                    || peer.mac != client.mac
                    || client.history.health.front().is_some_and(|(at, s)| {
                        *at > previous && s.max_driver_delay_us.is_some_and(|us| us >= 10_000)
                    })
                {
                    return None;
                }
                Some((slot, client.associated, peer.audio.get()))
            });
            self.sample(now, streams);
        }
        if let Some(p) = &self.pending
            && !busy
            && Self::idle(session, self.idle_since.unwrap_or(now), now)
        {
            let since = *self.idle_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= IDLE {
                return Err(shared_fallback(format_args!(
                    "controllers idle after sustained audio loss ({:.2}%, recent shared {:.2}%)",
                    f64::from(p.loss) / 100.0,
                    f64::from(p.baseline) / 100.0
                )));
            }
        } else {
            self.idle_since = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::wifi::is_station_change;

    fn audio(periods: u64, dropped: u64, unacked: u64) -> AudioDelivery {
        AudioDelivery {
            submitted: periods - dropped,
            expired: dropped,
            stereo_unacked: unacked,
            ..Default::default()
        }
    }

    #[test]
    fn audio_split_failed_setup_preserves_the_last_playback_comparison() -> io::Result<()> {
        use crate::session::wifi::{interface, passive::Trials};
        let mut trials = Trials::default();
        let history = super::super::History::default();
        let pick = |time, trials: &Trials| {
            history.split_channel(
                149,
                &[36, 40, 149],
                time,
                &interface::Nearby::default(),
                trials,
            )
        };
        trials.record(36, SplitOutcome::Measured(198), 100);
        trials.record(40, SplitOutcome::Measured(656), 110);
        assert_eq!(pick(120, &trials), Some(36));
        // Silent discovery followed by a saved controller leaving before Hello.
        for (at, attempted) in [(130, false), (150, true)] {
            let start = Instant::now();
            let mut watch = SplitWatch::new(start, None);
            watch.progress(start, attempted.then_some(start), false)?;
            let result = watch.progress(start + SETUP, None, false);
            trials.record(36, watch.outcome(&result).unwrap(), at);
        }
        assert_eq!(pick(1949, &trials), Some(40));
        assert_eq!(pick(1950, &trials), Some(36));
        assert_eq!(trials.outcome(36, 1950), Some(SplitOutcome::Measured(198)));
        // A failed join cannot refresh the measurement's 24-hour lifetime.
        assert_eq!(trials.outcome(36, 86500), None);
        Ok(())
    }

    #[test]
    fn audio_split_distinguishes_a_silent_channel_from_failed_setup() -> io::Result<()> {
        let start = Instant::now();
        for (setup, expected) in [
            (None, SplitOutcome::Empty),
            (Some(start), SplitOutcome::SetupFailed),
        ] {
            let mut watch = SplitWatch::new(start, None);
            watch.progress(start, setup, false)?;
            let result = watch.progress(start + SETUP, None, false);
            assert_eq!(watch.outcome(&result), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn audio_split_allows_a_late_join_and_falls_back_on_timeout_or_loss() -> io::Result<()> {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut watch = SplitWatch::new(start, None);
        watch.progress(at(13), None, false)?;
        assert!(
            watch
                .progress(at(14), None, false)
                .as_ref()
                .is_err_and(is_station_change)
        );
        watch.progress(at(21), Some(at(13)), false)?;
        assert!(
            watch
                .progress(at(22), Some(at(13)), false)
                .as_ref()
                .is_err_and(is_station_change)
        );
        watch.progress(at(21), None, true)?;
        watch.progress(at(120), None, true)?;
        assert!(
            watch
                .progress(at(121), None, false)
                .as_ref()
                .is_err_and(is_station_change)
        );
        Ok(())
    }

    #[test]
    fn audio_split_keeps_the_channel_between_failed_saved_controller_attempts() -> io::Result<()> {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let retry = || -> io::Result<_> {
            let mut watch = SplitWatch::new(start, None);
            watch.progress(at(5), Some(start), false)?;
            watch.progress(at(9), None, false)?;
            watch.progress(at(14), Some(at(9)), false)?;
            // Channel 44 lost its second association at the original deadline.
            watch.progress(at(14), None, false)?;
            watch.progress(at(18), None, false)?;
            Ok(watch)
        };
        let mut watch = retry()?;
        watch.progress(at(18), Some(at(18)), false)?;
        watch.progress(at(23), Some(at(18)), false)?;
        watch.progress(at(24), None, true)?;
        assert!(retry()?.progress(at(19), None, false).is_err());
        let mut watch = retry()?;
        watch.progress(at(18), Some(at(18)), false)?;
        assert!(watch.progress(at(26), Some(at(18)), false).is_err());
        assert!(watch.progress(at(26), Some(at(26)), false).is_err());
        Ok(())
    }

    fn baseline(loss: u16, feedback: bool) -> Option<(Score, Duration)> {
        Some((Score { loss, feedback }, Duration::from_secs(3600)))
    }

    #[test]
    fn audio_split_replays_the_interference_burst_and_slower_shared_playback() {
        // Five-second deltas from the 149 playback sample. The last column
        // is explicit missed ACKs. This driver sometimes omits TX reports.
        let shared = [
            (611, 112, 0),
            (629, 98, 1),
            (621, 107, 1),
            (627, 91, 1),
            (633, 130, 3),
            (619, 81, 1),
            (629, 124, 1),
            (613, 156, 3),
            (627, 66, 2),
            (624, 58, 0),
            (638, 88, 0),
            (629, 4, 1),
        ];
        let start = Instant::now();
        let mut meter = meter::Meter::default();
        let mut cumulative = AudioDelivery::default();
        let mut feed = |a| meter.sample(std::iter::once((1, start, a)));
        feed(cumulative);
        let mut measured = None;
        for (periods, dropped, missed) in shared {
            cumulative.submitted += periods - dropped;
            cumulative.expired += dropped;
            cumulative.stereo_unacked += missed;
            measured = feed(cumulative);
        }
        let measured = measured.unwrap();
        assert_eq!(measured.loss, 1486);
        // The last 185 periods on 36 contain all 72 drops. Complete
        // that truncated window with clean playback, then repeat the
        // incident across a window boundary. Neither warrants a move.
        for prior in [None, baseline(0, true), baseline(measured.loss, false)] {
            let mut watch = SplitWatch::new(start, prior);
            let mut total = AudioDelivery::default();
            let trace = [
                (0, 0, 0),
                (627, 0, 1),
                (619, 0, 3),
                (185 + 440, 72, 0),
                (625, 0, 0),
                (625, 38, 0),
                (625, 34, 0),
                (625, 0, 0),
            ];
            for (i, (periods, dropped, missed)) in trace.into_iter().enumerate() {
                total.submitted += periods - dropped;
                total.expired += dropped;
                total.stereo_unacked += missed;
                watch.sample(
                    start + Duration::from_secs(i as u64 * 5),
                    std::iter::once((1, start, total)),
                );
                assert!(watch.pending.is_none());
            }
        }
    }

    #[test]
    fn audio_split_requires_recent_and_materially_better_shared_delivery() {
        let start = Instant::now();
        for (prior, dropped, missed, fallback) in [
            (None, 200, 0, false),
            (baseline(1486, false), 120, 0, false), // 19.2% vs 14.86%
            (baseline(1486, false), 150, 0, true),
            (baseline(100, false), 24, 0, false),
            (baseline(100, false), 25, 0, true),
            (baseline(0, false), 0, 100, false),
            (baseline(0, true), 0, 100, true),
            (baseline(0, true), 0, 0, false),
            (
                Some((
                    Score {
                        loss: 0,
                        feedback: true,
                    },
                    Duration::from_secs(20),
                )),
                200,
                0,
                false,
            ),
        ] {
            let mut watch = SplitWatch::new(start, prior);
            for i in 0..=12 {
                let time = start + Duration::from_secs(i * 5);
                let stream = (1, start, audio(i * 625, i * dropped, i * missed));
                watch.sample(time, std::iter::once(stream));
                assert_eq!(
                    watch.pending.is_some(),
                    fallback && i >= 4,
                    "{prior:?} {dropped} {missed} window {i}"
                );
                if watch.pending.is_some() {
                    break;
                }
            }
        }
    }

    #[test]
    fn audio_split_cancels_pending_fallback_on_recovery_or_expired_baseline() {
        let start = Instant::now();
        let at = |i| start + Duration::from_secs(i * 5);
        let mut watch = SplitWatch::new(start, baseline(43, true));
        let mut play = |i, cumulative| {
            watch.sample(
                at(i),
                std::iter::once((1, start, audio(i * 625, cumulative, 0))),
            );
            watch.pending.is_some()
        };
        for i in 0..=4 {
            assert_eq!(play(i, i * 70), i == 4);
        }
        assert!(!play(5, 280)); // a clean window from this headset
        for i in 6..=9 {
            assert_eq!(play(i, (i - 1) * 70), i == 9);
        }
        watch.sample(at(10), std::iter::empty());
        assert!(watch.pending.is_some()); // pause after sustained loss
        watch.sample(at(720), std::iter::empty());
        assert!(watch.pending.is_none());
    }

    #[test]
    fn audio_split_never_pools_slots_pauses_or_reassociations() {
        let start = Instant::now();
        let mut watch = SplitWatch::new(start, baseline(100, true));
        let mut play = |i: u64, slot, association, n: u64| {
            let now = start + Duration::from_secs(i * 5);
            let stream = (slot, association, audio(n * 625, n * 100, 0));
            watch.sample(now, std::iter::once(stream));
            watch.pending.is_some()
        };
        for i in 0..=3 {
            assert!(!play(i, 1, start, i));
        }
        assert!(!play(4, 1, start, 3)); // paused
        assert!(!play(5, 1, start, 4));
        assert!(!play(6, 1, start, 0)); // counter reset
        assert!(!play(7, 1, start, 1));
        assert!(!play(8, 2, start, 2));
        assert!(!play(9, 2, start, 3));
        assert!(!play(10, 2, start, 4));
        let next = start + Duration::from_secs(55);
        for n in 0..=3 {
            assert!(!play(11 + n, 2, next, n + 5));
        }
        assert!(play(15, 2, next, 9));
    }
}
