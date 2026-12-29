// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;
use crate::status::AudioDelivery;

#[test]
fn audio_channels_rank_only_available_channels_and_keep_healthy_links() {
    let mut a = Learning::new(Mode::Independent);
    let scan = [36, 6, 44, 48, 161];
    let mut busy = [0; interface::CHANNELS.len()];
    busy[interface::CHANNELS.iter().position(|&v| v == 44).unwrap()] = 8;
    let best = |a: &Learning| a.choose(36, &scan, 100, &busy, |_| true);
    let score = |loss| Score {
        loss,
        feedback: true,
    };
    assert_eq!(best(&a), None);
    a.observe(36, score(190), 100);
    assert_eq!(best(&a), Some(48));
    assert_eq!(a.choose(36, &scan, 100, &busy, |ch| ch != 48), Some(161));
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
