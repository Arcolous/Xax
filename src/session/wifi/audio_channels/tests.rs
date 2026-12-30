// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;
use crate::status::AudioDelivery;

fn network(primary: u32, center: u8, dbm: i32, age: u32, load: Option<u8>) -> interface::Nearby {
    use super::super::netlink::Attributes;
    let mut row = Attributes::default();
    row.number(2, primary);
    row.number(7, (dbm * 100) as u32);
    row.number(10, age);
    let mut ies = vec![192, 5, 1, center, 0, 255, 255];
    if let Some(load) = load {
        ies.extend([11, 5, 3, 0, load, 0, 0]);
    }
    row.put(6, &ies);
    let mut dump = Attributes::default();
    dump.put(47 | 0x8000, row.bytes());
    interface::nearby_channels(dump.bytes())
}

#[test]
fn audio_split_ranks_only_permitted_channels_outside_the_station_block() {
    let mut history = History::default();
    let legal = [149, 161, 153, 1, 36, 40, 44, 48];
    let trials = Default::default();
    let mut nearby = network(5745, 155, -51, 500, None);
    assert_eq!(
        history.split_channel(149, &legal, 100, &nearby, &trials),
        Some(36)
    );
    assert_eq!(
        history.split_channel(149, &legal[..4], 100, &nearby, &trials),
        None
    );
    nearby.costs[0] = interface::STRONG_AP;
    assert_eq!(
        history.split_channel(149, &legal, 100, &nearby, &trials),
        Some(40)
    );
    nearby.utilization[2] = Some(240);
    assert_eq!(
        history.split_channel(149, &legal, 100, &nearby, &trials),
        Some(44)
    );
    let score = |loss| Score {
        loss,
        feedback: true,
    };
    history.update(48, score(30), 90);
    assert_eq!(
        history.split_channel(149, &legal, 100, &nearby, &trials),
        Some(48)
    );
    assert_eq!(
        history.split_channel(149, &legal[..7], 100, &nearby, &trials),
        Some(44)
    );
    history.update(48, score(200), 99);
    assert_eq!(
        history.split_channel(149, &legal, 100, &nearby, &trials),
        Some(44)
    );
    assert_eq!(
        history.split_channel(
            149,
            &legal,
            100,
            &network(5180, 42, -51, 500, None),
            &trials
        ),
        None
    );
}

#[test]
fn audio_split_learns_without_fixing_a_channel_or_overriding_live_congestion() {
    use super::super::passive::{SplitOutcome, Trials};
    let history = History::default();
    let mut trials = Trials::default();
    let legal = interface::CHANNELS;
    let mut nearby = interface::Nearby::default();
    let pick = |trials: &Trials, nearby: &interface::Nearby| {
        history.split_channel(149, &legal, 200, nearby, trials)
    };
    assert_eq!(pick(&trials, &nearby), Some(36));
    trials.record(36, SplitOutcome::Poor, 100);
    assert_eq!(pick(&trials, &nearby), Some(40));
    trials.record(40, SplitOutcome::Empty, 110);
    assert_eq!(pick(&trials, &nearby), Some(44));
    trials.record(48, SplitOutcome::Clean, 120);
    assert_eq!(pick(&trials, &nearby), Some(48));
    nearby.costs[6] = 1;
    assert_eq!(pick(&trials, &nearby), Some(44));
    nearby.costs[6] = interface::STRONG_AP;
    assert_eq!(pick(&trials, &nearby), Some(44));
    nearby.utilization[4] = Some(200);
    nearby.costs[2] = 5;
    assert_eq!(pick(&trials, &nearby), Some(165));
}

#[test]
fn audio_split_reconsiders_a_quiet_band_after_poor_trials_expire_from_cooldown() {
    use super::super::passive::{SplitOutcome, Trials};
    let history = History::default();
    let mut trials = Trials::default();
    let legal = [36, 40, 44, 48, 149, 153, 157, 161, 165];
    let mut nearby = network(5745, 155, -48, 300, Some(35));
    let pick = |now, nearby: &interface::Nearby, trials: &Trials| {
        history.split_channel(149, &legal, now, nearby, trials)
    };
    for ch in [36, 40, 44, 48, 165] {
        trials.record(ch, SplitOutcome::Poor, 100);
    }
    assert_eq!(pick(1899, &nearby, &trials), None);
    assert!(matches!(
        pick(1900, &nearby, &trials),
        Some(36 | 40 | 44 | 48)
    ));
    // A clear 165 outranks the guard band when the low block is occupied.
    for i in [0, 2, 4, 6] {
        nearby.costs[i] = interface::STRONG_AP;
    }
    assert_eq!(pick(1900, &nearby, &trials), Some(165));
    trials.record(165, SplitOutcome::Refused, 100);
    assert_eq!(pick(1900, &nearby, &trials), None);
}

#[test]
fn audio_split_tries_another_clear_channel_when_sharing_is_also_degraded() {
    use super::super::passive::{SplitOutcome, Trials};
    let history = History::default();
    let mut trials = Trials::default();
    let mut nearby = interface::Nearby::default();
    let legal = [149, 153, 157, 161, 36, 40, 44];
    let time = 2000;
    trials.record(36, SplitOutcome::Poor, 900);
    trials.record(40, SplitOutcome::Poor, 1999);
    assert!(trials.cooling(time, None));
    assert!(trials.cooling(time, Some(200)));
    assert!(trials.cooling(time, Some(2001)));
    assert!(!trials.cooling(time, Some(1200)));
    assert_eq!(
        history.split_channel(149, &legal, time, &nearby, &trials),
        Some(44)
    );
    nearby.costs[4] = interface::STRONG_AP;
    assert_eq!(
        history.split_channel(149, &legal, time, &nearby, &trials),
        None
    );
    for result in [SplitOutcome::Poor, SplitOutcome::Refused] {
        trials.record(44, result, time);
        assert!(trials.cooling(time, Some(1200)));
    }
    trials.record(36, SplitOutcome::Empty, time);
    trials.record(40, SplitOutcome::Clean, time);
    assert!(trials.cooling(time, Some(1200)));
}

#[test]
fn audio_split_prefers_a_clear_alternative_after_sustained_headset_loss() {
    use super::super::passive::{SplitOutcome, Trials};
    let history = History::default();
    let legal = [149, 153, 157, 161, 36, 40, 44, 48, 165];
    let mut trials = Trials::default();
    let mut nearby = interface::Nearby::default();
    // The last completed minute on 40 measured 6.56% loss. A brief
    // recovery had cancelled the idle fallback. The older failures on
    // 44, 48 and 165 were all outside their half-hour cooldowns.
    let now = 30_000;
    for (ch, age) in [(48, 27_772), (44, 24_962), (165, 22_805), (36, 1305)] {
        trials.record(ch, SplitOutcome::Poor, now - age);
    }
    trials.record(40, SplitOutcome::Measured(656), now - 45);
    let pick = |at, env: &interface::Nearby| history.split_channel(149, &legal, at, env, &trials);
    assert!(matches!(pick(now, &nearby), Some(44 | 48)));
    // Do not permanently blacklist a measured channel or move toward
    // high current utilization just because playback was bad earlier.
    assert_eq!(pick(now + 1800, &nearby), Some(40));
    for i in [4, 6, 11] {
        nearby.utilization[i] = Some(160);
    }
    assert_eq!(pick(now, &nearby), Some(40));
    assert_eq!(
        history.split_channel(149, &[36, 40, 149], now, &nearby, &trials),
        Some(40)
    );
    assert!(!trials.cooling(now, None));
}

#[test]
fn audio_split_uses_fresh_airtime_and_rotates_only_exact_ties() {
    use super::super::passive::{SplitOutcome, Trials};
    let history = History::default();
    let mut trials = Trials::default();
    let legal = [149, 48, 44, 40, 36, 165];
    let mut nearby = interface::Nearby::default();
    let pick = |t, env: &interface::Nearby, trials: &Trials| {
        history.split_channel(149, &legal, t, env, trials)
    };
    // No traffic data, including a driver which reports all zeros.
    for i in 0..4 {
        let choice = pick(i * 300, &nearby, &trials);
        assert_eq!(choice, Some(36 + (i * 4) as u8));
        nearby.airtime.fill(Some(0));
        assert_eq!(pick(i * 300 + 299, &nearby, &trials), choice);
    }
    nearby.airtime[0] = Some(80);
    nearby.airtime[2] = Some(60);
    nearby.airtime[4] = Some(40);
    nearby.airtime[6] = Some(2);
    nearby.airtime[11] = Some(120);
    trials.record(36, SplitOutcome::Clean, 10);
    for i in 1..8 {
        assert_eq!(pick(i * 300, &nearby, &trials), Some(48));
    }
    nearby.airtime[0] = None;
    nearby.costs[0] = 3;
    assert_eq!(pick(300, &nearby, &trials), Some(48));
    nearby.costs[0] = 0;
    assert_eq!(pick(300, &nearby, &trials), Some(48));
    // A missing counter does not make an untested channel quieter
    // than the channel that reported little activity.
    assert_eq!(pick(300, &nearby, &Trials::default()), Some(48));
    trials.record(36, SplitOutcome::Measured(250), 100);
    trials.record(48, SplitOutcome::Measured(120), 110);
    assert_eq!(pick(300, &nearby, &trials), Some(48));
    assert!(!trials.cooling(300, None));
    // A measured but imperfect channel remains usable when it is the only option.
    assert_eq!(
        history.split_channel(149, &[36], 300, &nearby, &trials),
        Some(36)
    );
}

#[test]
fn audio_split_never_uses_an_unavailable_or_overlapping_channel_on_generic_radios() {
    let history = History::default();
    let trials = Default::default();
    let nearby = interface::Nearby::default();
    for mask in 0..(1u16 << interface::CHANNELS.len()) {
        let legal: Vec<_> = interface::CHANNELS
            .iter()
            .enumerate()
            .filter_map(|(i, &ch)| (mask & (1 << i) != 0).then_some(ch))
            .collect();
        for &wifi in &legal {
            let xbox = history.split_channel(wifi, &legal, u64::from(mask) * 300, &nearby, &trials);
            let allowed = |&ch: &u8| match wifi {
                36..=48 => ch >= 149,
                149..=161 => matches!(ch, 36..=48 | 165),
                165 => (36..=161).contains(&ch),
                _ => ch >= 36,
            };
            assert_eq!(xbox.is_some(), legal.iter().any(allowed));
            if let Some(ch) = xbox {
                assert!(legal.contains(&ch) && allowed(&ch));
            }
        }
    }
}

#[test]
fn audio_channels_prefer_clear_spectrum_with_a_previously_healthy_saved_channel() {
    let mut a = Learning::new(Mode::Independent);
    let scan = [161, 149, 153, 157, 1, 36, 40, 44, 48];
    let nearby = network(5745, 155, -58, 50, None);
    let score = |loss| Score {
        loss,
        feedback: true,
    };
    a.observe(161, score(14), 100);
    assert_eq!(first(&a, 161, &scan, 100, &nearby, |_| true), None);
    a.observe(149, score(560), 101);
    assert_eq!(first(&a, 161, &scan, 102, &nearby, |_| true), Some(36));
    assert_eq!(first(&a, 149, &scan, 102, &nearby, |_| true), Some(36));
    assert_eq!(first(&a, 161, &scan, 102, &nearby, |ch| ch > 48), None);
    a.observe(48, score(20), 103);
    assert_eq!(first(&a, 161, &scan, 104, &nearby, |_| true), Some(48));
    assert_eq!(first(&a, 161, &scan, 104, &nearby, |ch| ch != 48), Some(36));
    for absent in [
        interface::Nearby::default(),
        network(5745, 155, -70, 0, None),
        network(5745, 155, -52, 25000, None),
        network(5745, 42, -55, 0, None),
    ] {
        assert_eq!(first(&a, 161, &scan, 104, &absent, |_| true), None);
    }
}

#[test]
fn audio_channels_two_recent_losses_survive_a_quiet_window_and_an_empty_cache() {
    let mut a = Learning::new(Mode::Independent);
    let scan = [161, 149, 153, 157, 36, 40];
    let score = |loss| Score {
        loss,
        feedback: false,
    };
    let empty = interface::Nearby::default();
    a.observe(149, score(560), 100);
    a.observe(161, score(482), 200);
    a.observe(161, score(14), 300);
    let saved = serde_json::to_vec(&a.history).unwrap();
    let mut b = Learning::new(Mode::Independent);
    b.history = serde_json::from_slice(&saved).unwrap();
    assert_eq!(first(&b, 161, &scan, 301, &empty, |_| true), Some(36));
    assert_eq!(first(&b, 161, &scan, 3700, &empty, |_| true), None);
    assert_eq!(b.history.score(161, 3700).unwrap().loss, 14);
    for mode in [
        Mode::Share,
        Mode::Dedicated(Some(161)),
        Mode::Receiver {
            ifindex: 1,
            resume: Some(161),
        },
    ] {
        b.mode = mode;
        assert_eq!(first(&b, 161, &scan, 301, &empty, |_| true), None);
    }
}

#[test]
fn audio_channels_block_search_respects_each_role_and_both_5ghz_groups() {
    let score = |loss| Score {
        loss,
        feedback: false,
    };
    for (current, peer, primary, center, inside) in [
        (161, 149, 5745, 155, [149, 153, 157, 161]),
        (36, 48, 5240, 42, [36, 40, 44, 48]),
    ] {
        let mut a = Learning::new(Mode::Dedicated(None));
        a.observe(peer, score(560), 100);
        a.observe(current, score(14), 110);
        let nearby = network(primary, center, -58, 30, None);
        let options: Vec<_> = interface::CHANNELS
            .into_iter()
            .filter(|&ch| ch != current)
            .collect();
        for mask in 0..1 << options.len() {
            let mut scan = vec![current];
            for (i, &ch) in options.iter().enumerate() {
                if mask & (1 << i) != 0 {
                    scan.push(ch);
                }
            }
            let clear: Vec<_> = scan
                .iter()
                .copied()
                .filter(|ch| *ch >= 36 && !inside.contains(ch))
                .collect();
            let trial = a.choose(current, &scan, 120, &nearby, |_| true);
            if clear.is_empty() {
                assert!(trial.is_none(), "{scan:?}");
            } else {
                let t = trial.unwrap();
                assert_eq!(t.first, clear[0], "{scan:?}");
                assert_eq!(t.others, clear[1..], "{scan:?}");
                assert_eq!(
                    t.first_dwell(current, &t.others),
                    ReconnectChannel::AudioSearch(clear.len() - 1)
                );
            }
        }
    }
}

#[test]
fn audio_channels_load_breaks_ties_without_displacing_verified_audio() {
    use super::super::netlink::Attributes;
    let mut dump = Attributes::default();
    for (primary, load) in [(5180, 230), (5200, 25), (5220, 97)] {
        let mut row = Attributes::default();
        row.number(2, primary);
        row.number(7, -7100i32 as u32);
        row.number(10, 5);
        row.put(11, &[11, 5, 3, 0, load, 0, 0]);
        dump.put(47 | 0x8000, row.bytes());
    }
    let nearby = interface::nearby_channels(dump.bytes());
    let mut a = Learning::new(Mode::Independent);
    let score = |loss| Score {
        loss,
        feedback: true,
    };
    a.observe(149, score(560), 100);
    a.observe(161, score(482), 100);
    let scan = [161, 149, 36, 44, 40, 48];
    let trial = a.choose(161, &scan, 101, &nearby, |_| true).unwrap();
    assert_eq!(trial.first, 48);
    assert_eq!(trial.others, [40, 44, 36]);
    a.observe(36, score(8), 101);
    assert_eq!(first(&a, 161, &scan, 102, &nearby, |_| true), Some(36));
    a.observe(36, score(420), 103);
    a.observe(44, score(250), 103);
    a.observe(161, score(5), 104);
    // No reason to leave a recovered channel for another troubled group.
    assert_eq!(first(&a, 161, &scan, 105, &nearby, |_| true), None);
}

fn first(
    a: &Learning,
    current: u8,
    scan: &[u8],
    now: u64,
    nearby: &interface::Nearby,
    allowed: impl Fn(u8) -> bool,
) -> Option<u8> {
    a.choose(current, scan, now, nearby, allowed)
        .map(|trial| trial.first)
}

#[test]
fn audio_channels_rank_only_available_channels_and_keep_healthy_links() {
    let mut a = Learning::new(Mode::Independent);
    let scan = [36, 6, 44, 48, 161];
    let mut busy = interface::Nearby::default();
    busy.costs[interface::CHANNELS.iter().position(|&v| v == 44).unwrap()] = 8;
    let best = |a: &Learning| first(a, 36, &scan, 100, &busy, |_| true);
    let score = |loss| Score {
        loss,
        feedback: true,
    };
    assert_eq!(best(&a), None);
    a.observe(36, score(190), 100);
    assert_eq!(best(&a), Some(48));
    assert_eq!(first(&a, 36, &scan, 100, &busy, |ch| ch != 48), Some(161));
    a.observe(149, score(2), 100); // revoked or unsupported
    a.observe(6, score(0), 100); // sharing prefers available 5 GHz
    a.observe(44, score(40), 100);
    assert_eq!(best(&a), Some(44));
    a.observe(161, score(10), 100);
    assert_eq!(best(&a), Some(161));
    a.observe(36, score(45), 100);
    assert_eq!(best(&a), None);
    a.observe(36, score(190), 100);
    a.observe(44, score(200), 100);
    a.observe(161, score(185), 100);
    a.observe(48, score(180), 100);
    assert_eq!(best(&a), None);
    a.observe(48, score(110), 100);
    assert_eq!(best(&a), Some(48));
}

#[test]
fn audio_channels_avoid_other_congested_choices_but_keep_verified_clean_sound() {
    let mut a = Learning::new(Mode::Independent);
    let mut busy = interface::Nearby::default();
    for (ch, weight) in interface::CHANNELS.into_iter().zip(&mut busy.costs) {
        if matches!(ch, 149 | 153 | 157 | 161) {
            *weight = interface::STRONG_AP;
        }
    }
    let scan = [149, 161, 153, 36, 1];
    let score = |loss| Score {
        loss,
        feedback: true,
    };
    let best = |a: &Learning| first(a, 149, &scan, 100, &busy, |_| true);
    a.observe(149, score(1041), 100);
    a.observe(161, score(80), 100);
    assert_eq!(best(&a), Some(36));
    // The alternative is not a blanket exclusion. A card may support
    // only the upper channels, or the lower band may be cooling down.
    assert_eq!(first(&a, 149, &scan, 100, &busy, |ch| ch != 36), Some(161));
    assert_eq!(
        first(&a, 149, &scan, 100, &interface::Nearby::default(), |_| {
            true
        }),
        Some(161)
    );
    a.observe(161, score(45), 100);
    assert_eq!(best(&a), Some(161));
    a.observe(36, score(45), 100);
    assert_eq!(best(&a), Some(36));
    a.observe(149, score(40), 100);
    assert_eq!(best(&a), None);
}

#[test]
fn audio_channels_rotate_only_equal_clear_candidates_after_an_empty_first_dwell() {
    let mut a = Learning::new(Mode::Independent);
    let busy = interface::Nearby::default();
    let poor = Score {
        loss: 560,
        feedback: false,
    };
    let original = [149, 36, 1, 40, 44];
    for (expected, retry) in [(36, None), (40, Some(36)), (44, Some(40)), (36, Some(44))] {
        a.observe(149, poor, 100);
        let mut scan = original;
        let trial = a.choose(149, &scan, 100, &busy, |_| true).unwrap();
        assert_eq!(trial.first, expected);
        assert_eq!(trial.retry_after, retry);
        a.try_first(trial, &mut scan);
        a.queued = a.history.clone();
        a.dirty = false;
        a.left_first_dwell(1);
        assert!(!a.dirty);
        a.left_first_dwell(expected);
        assert!(a.dirty);
        assert_eq!(a.history.score(149, 100).unwrap().loss, poor.loss);
        assert!(a.history.score(expected, 100).is_none());
        // A restart must remember the tie breaker without manufacturing
        // an audio rating or promoting the new channel.
        let saved = serde_json::to_vec(&a.history).unwrap();
        a = Learning::new(Mode::Independent);
        a.history = serde_json::from_slice(&saved).unwrap();
    }
    assert_eq!(
        first(&a, 149, &original, 101, &busy, |ch| ch != 40),
        Some(44)
    );
    a.observe(
        36,
        Score {
            loss: 10,
            feedback: true,
        },
        101,
    );
    assert_eq!(first(&a, 149, &original, 101, &busy, |_| true), Some(36));
    assert_eq!(first(&a, 149, &original, 90_000, &busy, |_| true), None);
}

#[test]
fn audio_channels_short_wait_requires_a_still_equal_unmeasured_choice() {
    let mut a = Learning::new(Mode::Dedicated(None));
    let scan = [149, 36, 40, 44];
    let mut busy = interface::Nearby::default();
    let score = |loss| Score {
        loss,
        feedback: false,
    };
    a.observe(149, score(560), 100);
    a.history.unanswered(149, 36);
    let trial = a.choose(149, &scan, 101, &busy, |_| true).unwrap();
    assert_eq!(trial.first, 40);
    assert_eq!(
        trial.first_dwell(149, &[44, 36]),
        ReconnectChannel::AudioRetry
    );
    assert_eq!(trial.first_dwell(149, &[44]), ReconnectChannel::AudioTrial);
    assert_eq!(
        trial.first_dwell(161, &[44, 36]),
        ReconnectChannel::AudioTrial
    );
    let retry = |a: &Learning, busy: &interface::Nearby, exclude| {
        a.choose(149, &scan, 101, busy, |ch| ch != exclude)
            .unwrap()
            .retry_after
    };
    assert_eq!(retry(&a, &busy, 0), Some(36));
    assert_eq!(retry(&a, &busy, 36), None); // cooldown
    busy.costs[0] = 1; // 36 no longer ties for first
    assert_eq!(retry(&a, &busy, 0), None);
    busy.costs[0] = interface::STRONG_AP;
    assert_eq!(retry(&a, &busy, 0), None);
    busy.costs[0] = 0;
    a.observe(36, score(15), 101);
    a.observe(40, score(15), 101);
    assert_eq!(retry(&a, &busy, 0), None); // both now have healthy playback
    a.observe(1, score(560), 100);
    a.history.unanswered(1, 6);
    let two = a.choose(1, &[1, 6, 11], 101, &busy, |_| true).unwrap();
    assert_eq!(two.first, 11);
    assert_eq!(two.retry_after, None);
    a.observe(149, score(560), 90_000);
    assert!(
        a.choose(149, &scan, 90_000, &busy, |_| true)
            .unwrap()
            .retry_after
            .is_none()
    );
}

#[test]
fn audio_channels_rotation_stays_within_every_permitted_subset_around_149() {
    let mut a = Learning::new(Mode::Independent);
    a.observe(
        149,
        Score {
            loss: 560,
            feedback: false,
        },
        100,
    );
    let mut busy = interface::Nearby::default();
    busy.costs = interface::CHANNELS.map(|ch| match ch {
        149 | 153 | 157 | 161 => interface::STRONG_AP,
        _ => 0,
    });
    let options: Vec<_> = interface::CHANNELS
        .into_iter()
        .filter(|&ch| ch != 149)
        .collect();
    for mask in 0..(1 << options.len()) {
        let mut scan = vec![149];
        for (i, &ch) in options.iter().enumerate() {
            if mask & (1 << i) != 0 {
                scan.push(ch);
            }
        }
        let clear: Vec<_> = [36, 40, 44, 48, 165]
            .into_iter()
            .filter(|ch| scan.contains(ch))
            .collect();
        let Some(trial) = a.choose(149, &scan, 100, &busy, |_| true) else {
            assert!(scan[1..].iter().all(|&ch| ch < 36), "{scan:?}");
            continue;
        };
        assert_eq!(trial.retry_after, None);
        assert_eq!(trial.rotate_from.is_some(), clear.len() > 1, "{scan:?}");
        if clear.is_empty() {
            assert!(scan.contains(&trial.first) && matches!(trial.first, 153 | 157 | 161));
            assert!(trial.others.is_empty());
        } else {
            assert_eq!(trial.first, clear[0], "{scan:?}");
            assert_eq!(trial.others, clear[1..], "{scan:?}");
            let mut repeat = Learning::new(Mode::Independent);
            repeat.history = a.history.clone();
            repeat.history.unanswered(149, trial.first);
            let next = repeat.choose(149, &scan, 101, &busy, |_| true).unwrap();
            assert_eq!(
                next.retry_after,
                (clear.len() > 1).then_some(trial.first),
                "{scan:?}"
            );
            assert_eq!(next.first, *clear.get(1).unwrap_or(&clear[0]), "{scan:?}");
        }
    }
}

#[test]
fn audio_channels_filter_extra_stops_for_generic_roles_bands_and_cooldowns() {
    let mut a = Learning::new(Mode::Independent);
    let score = |loss| Score {
        loss,
        feedback: false,
    };
    let mut busy = interface::Nearby::default();
    for (ch, weight) in interface::CHANNELS.into_iter().zip(&mut busy.costs) {
        if matches!(ch, 149 | 153 | 157 | 161) {
            *weight = interface::STRONG_AP;
        }
    }
    a.observe(149, score(500), 100);
    a.observe(48, score(120), 100);
    let scan = [149, 36, 1, 40, 6, 44, 48, 153, 161];
    let trial = a.choose(149, &scan, 100, &busy, |ch| ch != 40).unwrap();
    assert_eq!(trial.first, 36);
    assert_eq!(trial.others, [44]); // excludes congested, recently lost and poorer channels
    assert!(a.choose(149, &[149], 100, &busy, |_| true).is_none());
    let trial = a
        .choose(149, &[149, 153, 161], 100, &busy, |_| true)
        .unwrap();
    assert!(trial.others.is_empty());
    assert!(trial.rotate_from.is_none());
    a.observe(44, score(120), 100);
    let trial = a.choose(149, &[149, 44, 48], 100, &busy, |_| true).unwrap();
    assert!(trial.others.is_empty());
    assert!(trial.rotate_from.is_none());
    a.observe(149, score(85), 100);
    a.observe(36, score(10), 100);
    a.observe(44, score(20), 100);
    let trial = a.choose(149, &scan, 100, &busy, |_| true).unwrap();
    assert_eq!(trial.first, 36);
    assert!(trial.others.is_empty());
    a.observe(1, score(500), 100);
    let trial = a.choose(1, &[1, 6, 11], 100, &busy, |_| true).unwrap();
    assert_eq!((trial.first, trial.others), (6, vec![11]));
}

#[test]
fn audio_channels_do_not_pool_streams_or_infer_success_from_missing_reports() {
    let at = Instant::now();
    let mut m = meter::Meter::default();
    let no_status = |n: u64| AudioDelivery {
        submitted: 625 * n,
        ..Default::default()
    };
    let clean = |n: u64| AudioDelivery {
        stereo_acked: 625 * n,
        ..no_status(n)
    };
    let failed = |n: u64| AudioDelivery {
        stereo_acked: 615 * n,
        stereo_unacked: 10 * n,
        ..no_status(n)
    };
    for n in 0..12 {
        assert!(
            m.sample([(1, at, clean(n)), (2, at, failed(n))].into_iter())
                .is_none()
        );
    }
    let worst = m
        .sample([(1, at, clean(12)), (2, at, failed(12))].into_iter())
        .unwrap();
    assert!(worst.feedback && worst.loss >= POOR);
    for n in 0..24 {
        assert!(m.sample([(1, at, no_status(n))].into_iter()).is_none());
    }
    let local = m.sample([(1, at, no_status(24))].into_iter()).unwrap();
    assert!(!local.feedback && local.loss == 0);
    let mut m = meter::Meter::default();
    for n in 0..=18 {
        let start = if n < 10 { at } else { at + HEALTH_PERIOD };
        assert!(m.sample([(1, start, failed(n))].into_iter()).is_none());
    }
}

#[test]
fn small_changes_inform_selection_before_a_cache_write_is_due() {
    let mut a = Learning::new(Mode::Independent);
    let score = |loss| Score {
        loss,
        feedback: false,
    };
    let best = |a: &Learning| {
        first(a, 36, &[36, 44], 251, &interface::Nearby::default(), |_| {
            true
        })
    };
    a.observe(44, score(50), 1);
    a.observe(36, score(76), 125);
    a.queued = a.history.clone();
    assert_eq!(best(&a), Some(44));
    a.observe(36, score(52), 250);
    assert!(!a.dirty);
    assert_eq!(best(&a), None); // 0.02 points, below the 0.25 margin
    a.observe(36, score(51), 375);
    assert!(a.dirty); // 0.25 points since the snapshot, 0.01 since the last sample
    a.queued = a.history.clone();
    a.observe(36, score(51), 1274);
    assert!(!a.dirty);
    a.observe(36, score(51), 1275);
    assert!(a.dirty);
}

#[test]
fn sustained_loss_survives_another_headsets_longer_feedback_window() {
    let at = Instant::now();
    for reports in [false, true] {
        for failing in [1, 2] {
            let mut meter = meter::Meter::default();
            for n in 0..=12 {
                let result = meter.sample((1..=2).map(|id| {
                    let drops = if id == failing { 15 * n } else { 0 };
                    let submitted = 625 * n - drops;
                    (
                        id,
                        at,
                        AudioDelivery {
                            submitted,
                            superseded: drops,
                            stereo_acked: if reports { submitted } else { 0 },
                            ..Default::default()
                        },
                    )
                }));
                if n == 12 {
                    let score = result.expect("the poor headset can leave after this window");
                    assert_eq!(score.loss, 240);
                    assert_eq!(score.feedback, reports);
                } else {
                    assert!(result.is_none());
                }
            }
            if !reports {
                // Another clean minute from the surviving headset alone
                // is still too short to erase the completed loss sample.
                for n in 13..=24 {
                    assert!(
                        meter
                            .sample(
                                [(
                                    3 - failing,
                                    at,
                                    AudioDelivery {
                                        submitted: 625 * n,
                                        ..Default::default()
                                    }
                                )]
                                .into_iter()
                            )
                            .is_none()
                    );
                }
            }
        }
    }
}

#[test]
fn a_slow_second_headset_still_blocks_early_promotion() {
    let at = Instant::now();
    let mut meter = meter::Meter::default();
    for n in 0..=24 {
        let submitted = 625 * n;
        let result = meter.sample((1..=2).map(|id| {
            (
                id,
                at,
                AudioDelivery {
                    submitted,
                    stereo_acked: if id == 1 { submitted } else { 0 },
                    ..Default::default()
                },
            )
        }));
        if n < 24 {
            assert!(result.is_none());
        } else {
            let score = result.unwrap();
            assert!(!score.feedback && score.loss == 0);
        }
    }
}
