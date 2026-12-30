// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Choose the first stop of a closed reconnect scan from observed link health.
//! Never interrupt a controller or retune a computer's Wi-Fi connection.
use super::{
    Bonds, Client, Mac, ReconnectChannel, Session, Wireless,
    diagnostics::{HEALTH_PERIOD, ms},
};
use crate::status::{
    ChannelChange, ChannelOptimization, ChannelQuality, ChannelReason, HealthSample, PassiveChannel,
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const RECENT: Duration = Duration::from_secs(120);
const COOLDOWN: Duration = Duration::from_secs(30);
const LOCAL_DELAY_US: u64 = 10_000;

// A tuning hint is disposable. Keep it separate from controller credentials
// so an unreadable hint can never prevent authentication or change a bond.
pub(super) struct Channel {
    path: PathBuf,
    pub last: Option<u8>,
}

impl Channel {
    pub(super) fn load(bonds: &Bonds, radio: Mac) -> Self {
        let path = bonds.channel_path(radio);
        let last = Self::read(&path).unwrap_or_else(|e| {
            if e.kind() != io::ErrorKind::NotFound {
                eprintln!("Cannot read the saved radio channel: {e}");
            }
            None
        });
        Self { path, last }
    }

    fn read(path: &Path) -> io::Result<Option<u8>> {
        let input = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(path)?;
        let meta = input.metadata()?;
        if !meta.is_file() || !(1..=4).contains(&meta.len()) {
            return Ok(None);
        }
        let mut text = String::new();
        input.take(5).read_to_string(&mut text)?;
        let number = text.strip_suffix('\n').unwrap_or(&text);
        Ok(number
            .parse::<u8>()
            .ok()
            .filter(|ch| ch.to_string() == number))
    }

    // Only background workers write hints, never the input loop.
    pub fn remember(&mut self, channel: u8) {
        if channel == 0 || self.last == Some(channel) {
            return;
        }
        self.last = Some(channel);
        if let Err(e) = self.store(channel) {
            eprintln!("Cannot save radio channel {channel}: {e}");
        }
    }

    fn store(&self, channel: u8) -> io::Result<()> {
        crate::bonds::replace_state_file(&self.path, |file| writeln!(file, "{channel}"))?;
        File::open(self.path.parent().unwrap())?.sync_all()
    }
}

#[derive(Default)]
pub(super) struct Optimizer {
    // At most one entry per channel the transport can tune.
    losses: BTreeMap<u8, Instant>,
    last_change: Option<(Instant, ChannelChange)>,
}

fn wake_gap(sample: &HealthSample, min_us: u64, min_periods: f64) -> Option<bool> {
    let hz = sample.wake_hz.filter(|&hz| hz > 0.)?;
    let gap = sample.max_wake_interval_us?;
    let periods = gap as f64 / 1_000_000. * hz;
    Some(gap >= min_us && periods >= min_periods)
}

// The reconnect optimizer already has a confirmed loss. Keep the raw
// wake evidence available there even if input stopped before the loss.
fn stalled(sample: &HealthSample) -> bool {
    wake_gap(sample, 50_000, 5.).unwrap_or(false)
}

// None breaks this pad's streak in both the live rating and Wi-Fi learning.
pub(super) fn rated_stall(sample: &HealthSample) -> Option<bool> {
    if Duration::from_millis(sample.window_ms) < HEALTH_PERIOD
        || sample
            .max_driver_delay_us
            .is_some_and(|delay| delay >= LOCAL_DELAY_US)
    {
        return None;
    }
    // A half-second pause consumes a quarter of the link timeout. Repeated
    // pauses can pull the average wake rate down, but even then require
    // three periods so a steady slow cadence doesn't count as a stall.
    if wake_gap(sample, 500_000, 3.)? {
        return Some(true);
    }
    // Polls can be uneven at rest. An occasional button press or release
    // is too little input to judge ordinary gaps or establish recovery.
    (sample.report_hz >= 1.).then(|| stalled(sample))
}

// Shared sessions can measure a channel but never request a retune. Count
// each pad's completed windows once. Only a streak on one association can
// establish a rating, even when several pads share the same radio.
#[derive(Default)]
pub(super) struct Passive {
    pub stats: PassiveChannel,
    streaks: BTreeMap<u8, Streak>,
    last_loss: Option<Instant>,
    last_degraded: Option<Instant>,
}

struct Streak {
    associated: Instant,
    stalled: bool,
    count: u8,
}

impl Passive {
    pub fn observe(
        &mut self,
        slot: u8,
        associated: Instant,
        window: Option<HealthSample>,
        now: Instant,
    ) {
        let Some(stalled) = window.as_ref().and_then(rated_stall) else {
            self.streaks.remove(&slot);
            return;
        };
        self.stats.windows += 1;
        self.stats.stalled_windows += u64::from(stalled);
        let streak = self.streaks.entry(slot).or_insert(Streak {
            associated,
            stalled,
            count: 0,
        });
        if streak.associated != associated || streak.stalled != stalled {
            *streak = Streak {
                associated,
                stalled,
                count: 0,
            };
        }
        streak.count = streak.count.saturating_add(1);
        if stalled && streak.count >= 2 {
            self.degraded(now);
        } else if !stalled
            && streak.count >= 3
            && [self.last_loss, self.last_degraded]
                .into_iter()
                .flatten()
                .all(|at| now.saturating_duration_since(at) > RECENT)
        {
            self.stats.quality = Some(ChannelQuality::Stable);
        }
    }

    fn lost(&mut self, now: Instant) {
        self.stats.link_losses += 1;
        if self
            .last_loss
            .replace(now)
            .is_some_and(|at| now.saturating_duration_since(at) <= RECENT)
        {
            self.degraded(now);
        }
    }

    pub(super) fn degraded(&mut self, now: Instant) {
        self.last_degraded = Some(now);
        self.stats.quality = Some(ChannelQuality::Degraded);
    }
}

impl Optimizer {
    pub(super) fn available(&self, channel: u8, now: Instant) -> bool {
        self.losses
            .get(&channel)
            .is_none_or(|&at| now.saturating_duration_since(at) > RECENT)
            && self
                .last_change
                .is_none_or(|(at, _)| now.saturating_duration_since(at) >= COOLDOWN)
    }

    pub(super) fn audio_change(&mut self, from_channel: u8, to_channel: u8, now: Instant) {
        self.last_change = Some((
            now,
            ChannelChange {
                ms_ago: 0,
                from_channel,
                to_channel,
                reason: ChannelReason::AudioDelivery,
            },
        ));
        println!(
            "Trying channel {to_channel} after sustained audio loss. Previous channel {from_channel}."
        );
    }

    fn choose(
        &mut self,
        now: Instant,
        client: &Client,
        current: u8,
        alternatives: impl Iterator<Item = u8>,
    ) -> Option<ChannelChange> {
        let recent = |at| now.saturating_duration_since(at) <= RECENT;
        let previous = self.losses.insert(current, now);
        if self
            .last_change
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < COOLDOWN)
        {
            return None;
        }

        // Slow local delivery is evidence neither for nor against a channel.
        // Stop at that window so earlier stalls cannot form a consecutive pair.
        let samples = |channel| {
            client
                .history
                .health
                .iter()
                .filter(move |(at, sample)| {
                    sample.channel == channel
                        && recent(*at)
                        && Duration::from_millis(sample.window_ms) >= HEALTH_PERIOD
                })
                .take_while(|(_, sample)| {
                    sample
                        .max_driver_delay_us
                        .is_none_or(|delay| delay < LOCAL_DELAY_US)
                })
        };
        let reason = if previous.is_some_and(recent) {
            ChannelReason::RepeatedLoss
        } else {
            // Require a real loss after two consecutive bad windows on this
            // association. A spike, weak signal or idle input alone never moves it.
            let mut windows = samples(current);
            for _ in 0..2 {
                let (at, sample) = windows.next()?;
                if *at < client.associated || !stalled(sample) {
                    return None;
                }
            }
            ChannelReason::WakeGaps
        };

        // Avoid recent losses. Prefer a proven smooth channel to an untried
        // one, preserving the transport's normal scan order for ties.
        let (next, _) = alternatives
            .filter(|ch| !self.losses.get(ch).is_some_and(|&at| recent(at)))
            .filter_map(|ch| {
                let sample = samples(ch).next().map(|(_, sample)| sample);
                if sample.is_some_and(stalled) {
                    return None;
                }
                let proven =
                    sample.is_some_and(|s| s.report_hz > 0. || s.wake_hz.is_some_and(|hz| hz > 0.));
                Some((ch, proven))
            })
            .min_by_key(|&(_, proven)| !proven)?;
        Some(ChannelChange {
            ms_ago: 0,
            from_channel: current,
            to_channel: next,
            reason,
        })
    }

    pub fn snapshot(&self, now: Instant) -> ChannelOptimization {
        ChannelOptimization {
            last_change: self.last_change.map(|(at, change)| ChannelChange {
                ms_ago: ms(now, at),
                ..change
            }),
        }
    }
}

impl<R: Wireless> Session<'_, R> {
    // Only the radio's loss notification and the Wi-Fi receive timeout take
    // this path. Local teardown, authentication and USB errors never count.
    pub(super) fn signal_lost(
        &mut self,
        id: u8,
        reason: &'static str,
        now: Instant,
    ) -> io::Result<()> {
        let client = &self.clients.0[&id];
        let eligible = self.clients.0.len() == 1
            && client.input_ready()
            && client.retirement().is_none()
            && self.pair.opened_at.is_none()
            && self.pair.candidate.is_none();
        if eligible && let Some(passive) = &mut self.passive {
            passive.lost(now);
        }
        let change = self
            .optimizer
            .as_mut()
            .filter(|_| eligible)
            .and_then(|opt| opt.choose(now, client, self.r.channel(), self.r.alternatives()));
        self.link_lost(id, reason)?;
        if let (Some(optimizer), Some(change)) = (&mut self.optimizer, change) {
            self.r.tune(change.to_channel, false)?;
            let started = Instant::now();
            self.pair
                .reconnect_scan(started, ReconnectChannel::Candidate);
            optimizer.last_change = Some((started, change));
            println!(
                "Automatic channel optimization: {} → {} ({})",
                change.from_channel, change.to_channel, change.reason
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Link;

    fn sample(channel: u8, wake_gap: u64) -> HealthSample {
        HealthSample {
            ms_ago: 0,
            window_ms: 5000,
            channel,
            signal_dbm: Some(-82),
            report_hz: 0.,
            max_report_interval_us: None,
            max_driver_delay_us: None,
            wake_hz: Some(123.),
            max_wake_interval_us: Some(wake_gap),
        }
    }

    fn playing(wake_gap: u64) -> HealthSample {
        HealthSample {
            report_hz: 123.,
            max_report_interval_us: Some(wake_gap),
            ..sample(44, wake_gap)
        }
    }

    #[test]
    fn ordinary_gaps_require_activity_and_five_wake_intervals() {
        let rating = |reports, wakes, gap| {
            rated_stall(&HealthSample {
                report_hz: reports,
                wake_hz: Some(wakes),
                ..sample(44, gap)
            })
        };
        assert_eq!(rating(0.8, 100., 50_000), None);
        assert_eq!(rating(1., 100., 50_000), Some(true));
        assert_eq!(rating(1., 125., 49_999), Some(false));
        assert_eq!(rating(1., 15., 65_000), Some(false));
        assert_eq!(rating(0., 100., 499_999), None);
    }

    #[test]
    fn resting_pad_neither_downgrades_play_nor_proves_recovery() {
        let mut passive = Passive::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        // Xbox One resting alongside a Series controller with headset audio.
        let idle = HealthSample {
            wake_hz: Some(55.8),
            ..sample(44, 138_589)
        };
        let single = HealthSample {
            report_hz: 0.2,
            wake_hz: Some(47.1),
            ..sample(44, 140_142)
        };
        for (t, quiet) in [(5, idle), (10, single), (15, idle)] {
            passive.observe(1, start, Some(playing(8_000)), at(t));
            passive.observe(2, start, Some(quiet), at(t));
        }
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Stable));
        assert_eq!(passive.stats.windows, 3);
        assert_eq!(passive.stats.stalled_windows, 0);

        // Two active stalls separated by rest cannot form a pair.
        for (t, window) in [(20, playing(80_000)), (25, idle), (30, playing(80_000))] {
            passive.observe(1, start, Some(window), at(t));
        }
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Stable));
        passive.observe(1, start, Some(playing(80_000)), at(35));
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Degraded));
        for t in (40..=170).step_by(5) {
            passive.observe(1, start, Some(sample(44, 8_000)), at(t));
        }
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Degraded));
        assert_eq!(passive.stats.windows, 6);
        assert_eq!(passive.stats.stalled_windows, 3);
    }

    #[test]
    fn severe_irregular_silence_counts_even_with_little_or_no_input() {
        let mut passive = Passive::default();
        let start = Instant::now();
        let quiet = HealthSample {
            wake_hz: Some(6.),
            ..sample(44, 500_000)
        };
        for excluded in [
            HealthSample {
                wake_hz: Some(2.),
                ..quiet
            },
            HealthSample {
                max_driver_delay_us: Some(10_000),
                ..quiet
            },
            HealthSample {
                window_ms: 4999,
                ..quiet
            },
            HealthSample {
                wake_hz: None,
                ..quiet
            },
            HealthSample {
                max_wake_interval_us: None,
                ..quiet
            },
        ] {
            assert_eq!(rated_stall(&excluded), None);
        }
        passive.observe(1, start, Some(quiet), start + HEALTH_PERIOD);
        assert_eq!(passive.stats.quality, None);
        let sparse = HealthSample {
            report_hz: 0.2,
            wake_hz: Some(2.8),
            ..sample(44, 1_300_698)
        };
        passive.observe(1, start, Some(sparse), start + HEALTH_PERIOD * 2);
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Degraded));
        assert_eq!(passive.stats.stalled_windows, 2);
        assert_eq!(passive.stats.link_losses, 0);
    }

    #[test]
    fn passive_windows_do_not_bridge_slots_reconnections_or_local_delays() {
        let mut passive = Passive::default();
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let bad = playing(80_000);
        let good = playing(8_000);
        passive.observe(1, start, Some(bad), at(5));
        passive.observe(2, start, Some(bad), at(5));
        let reconnected = at(6);
        passive.observe(1, reconnected, Some(bad), at(11));
        passive.observe(
            1,
            reconnected,
            Some(HealthSample {
                max_driver_delay_us: Some(10_000),
                ..bad
            }),
            at(16),
        );
        passive.observe(1, reconnected, Some(bad), at(21));
        passive.observe(1, reconnected, None, at(26));
        passive.observe(1, reconnected, Some(bad), at(31));
        assert_eq!(passive.stats.windows, 5);
        assert_eq!(passive.stats.quality, None);
        passive.observe(1, reconnected, Some(bad), at(36));
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Degraded));
        for sec in (41..=156).step_by(5) {
            passive.observe(1, reconnected, Some(good), at(sec));
        }
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Degraded));
        passive.observe(1, reconnected, Some(good), at(161));
        assert_eq!(passive.stats.quality, Some(ChannelQuality::Stable));
    }

    #[test]
    fn rank_uses_only_recent_permitted_channels_and_observes_cooldown() {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let start = client.associated;
        let at = |secs| start + Duration::from_secs(secs);
        let mut opt = Optimizer::default();
        let list = || [1, 44, 48, 6].into_iter();
        assert!(opt.choose(start, &client, 36, list()).is_none());
        // The previous loss is old enough to ignore.
        assert!(opt.choose(at(121), &client, 36, list()).is_none());
        client.history.health.extend([
            (at(119), sample(165, 8000)), // outside this radio's plan
            (at(114), sample(44, 8000)),
            (at(109), sample(48, 8000)),
            (at(104), sample(6, 120_000)),
        ]);
        let change = opt.choose(at(122), &client, 36, list()).unwrap();
        assert_eq!(change.to_channel, 44);
        opt.last_change = Some((at(122), change));
        for t in [130, 151] {
            assert!(
                opt.choose(at(t), &client, 44, [36, 1, 48].into_iter())
                    .is_none()
            );
        }
        assert!(
            opt.choose(at(152), &client, 44, [36, 6].into_iter())
                .is_none()
        );
        let next = opt
            .choose(at(153), &client, 44, [36, 1, 48].into_iter())
            .unwrap();
        assert_eq!(next.to_channel, 48);
        assert_eq!(opt.snapshot(at(153)).last_change.unwrap().ms_ago, 31_000);
        // Once the observations expire, use the transport's order for ties.
        assert!(opt.choose(at(300), &client, 36, list()).is_none());
        assert_eq!(
            opt.choose(at(301), &client, 36, list()).unwrap().to_channel,
            1
        );
    }

    #[test]
    fn slow_local_delivery_cannot_prove_a_channel_is_smooth_or_bridge_bad_windows() {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let at = |secs| client.associated + Duration::from_secs(secs);
        let delayed = HealthSample {
            max_driver_delay_us: Some(10_000),
            ..sample(44, 80_000)
        };
        client.history.health.extend([
            (at(15), sample(36, 80_000)),
            (
                at(10),
                HealthSample {
                    channel: 36,
                    ..delayed
                },
            ),
            (at(5), sample(36, 80_000)),
            (at(0), delayed),
        ]);
        let mut opt = Optimizer::default();
        let list = || [1, 44].into_iter();
        assert!(opt.choose(at(16), &client, 36, list()).is_none());
        let change = opt.choose(at(17), &client, 36, list()).unwrap();
        assert_eq!(change.to_channel, 1);
        assert_eq!(change.reason, ChannelReason::RepeatedLoss);
    }

    #[test]
    fn a_single_spike_slow_polling_driver_delay_and_old_connections_are_insufficient() {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let start = client.associated;
        let now = start + Duration::from_secs(15);
        let gap = sample(36, 80_000);
        for previous in [
            (start - Duration::from_secs(1), gap),
            (start, sample(36, 8000)),
            (
                start,
                HealthSample {
                    max_driver_delay_us: Some(10_000),
                    ..gap
                },
            ),
            (
                start,
                HealthSample {
                    wake_hz: Some(12.5),
                    ..gap
                },
            ),
            (
                start,
                HealthSample {
                    window_ms: 1200,
                    ..gap
                },
            ),
        ] {
            client.history.health = [(now, gap), previous].into();
            assert!(
                Optimizer::default()
                    .choose(now, &client, 36, [1].into_iter())
                    .is_none()
            );
        }
    }
}
