//! Choose the first stop of a closed reconnect scan from observed link health.
//! Never interrupt a controller or retune a computer's Wi-Fi connection.
use super::{
    Client, ReconnectChannel, Session, Wireless,
    diagnostics::{HEALTH_PERIOD, ms},
};
use crate::status::{ChannelChange, ChannelOptimization, ChannelReason, HealthSample};
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

const RECENT: Duration = Duration::from_secs(120);
const COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Optimizer {
    // At most one entry per channel the transport can tune.
    losses: BTreeMap<u8, Instant>,
    last_change: Option<(Instant, ChannelChange)>,
}

fn stalled(sample: &HealthSample) -> bool {
    // A quiet gamepad can stop sending input. Polls continue at rest. Avoid
    // penalizing a slower polling cadence.
    let (Some(hz), Some(gap)) = (sample.wake_hz, sample.max_wake_interval_us) else {
        return false;
    };
    let periods = gap as f64 / 1_000_000. * hz;
    gap >= 50_000 && periods >= 5.
}

impl Optimizer {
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
                        .is_none_or(|delay| delay < 10_000)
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
        let change = self
            .optimizer
            .as_mut()
            .filter(|_| {
                self.clients.0.len() == 1
                    && client.input_ready()
                    && client.retirement().is_none()
                    && self.pair.opened_at.is_none()
                    && self.pair.candidate.is_none()
            })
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
