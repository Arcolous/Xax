// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

pub(super) fn shared(policy: RadioPolicy) -> Wifi<Recording> {
    let mut r = radio();
    r.shared = true;
    r.split = true;
    r.io.policy = RadioPolicy {
        split_stereo: true,
        ..policy
    };
    r.io.fast_playback = policy.fixed_stereo[1];
    r
}

#[test]
fn split_adaptive_cards_measure_input_before_changing_host_timing() -> io::Result<()> {
    use Motion::{Delayed, Fast, Idle};
    for policy in [
        RadioPolicy::CARD,
        intel_card().card_policy(TxCapabilities {
            ap_uapsd: false,
            ..FULL_TX
        }),
    ] {
        let mut r = shared(policy);
        let mut s = two_pads(&mut r);
        let start = setup(&mut s, false)?;
        assert!(!s.can_recover_replies());
        for (n, (motion, held)) in (0..).zip([
            (Idle, 0),
            (Delayed, 0),
            (Fast, 25),
            (Fast, 25),
            (Delayed, 25),
            (Delayed, 0),
        ]) {
            let t = start + Duration::from_secs(n);
            assert_eq!(second(&mut s, t, &[motion], true)?, held, "window {n}");
            assert_eq!(
                s.playback_settings(t + Duration::from_secs(1), false).rate,
                PlaybackRate::Normal
            );
        }
        assert!(s.r.io.changes.borrow().is_empty());
        assert!(s.r.io.stations.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn split_requires_admission_and_leaves_the_preset_second_slot_open() -> io::Result<()> {
    let mut r = shared(RadioPolicy::CARD);
    let mut s = two_pads(&mut r);
    let start = setup(&mut s, false)?;
    s.r.shared = false;
    assert!(!s.can_compare_stereo(start));
    s.r.shared = true;
    s.r.io.policy.split_stereo = false;
    assert!(!s.can_compare_stereo(start));

    let mut r = shared(mt7922_card().card_policy(FULL_TX));
    let mut s = two_pads(&mut r);
    let start = trial(&mut s)?;
    assert_eq!(second(&mut s, start, &[Motion::Delayed], true)?, 0);
    assert!(s.r.io.stations.borrow().is_empty());
    Ok(())
}

// Keep two or more periods waiting at completion, then overrun the
// twelve-period reserve twice. Real wakes send every packet in this test.
// The initial pair of failures brings 36 back to 24 during active play.
#[test]
fn split_rate_recovery_requires_both_delayed_play_and_fresh_audio_loss() -> io::Result<()> {
    use PlaybackRate::{Higher, Normal};
    for (case, end) in [
        ("idle", 141),
        ("steady", 141),
        ("weak", 141),
        ("clean", 141),
        ("rejoin", 141),
        ("lost", 141),
        ("missing", 141),
        ("stopped", 141),
        ("negative on retry", 142),
        ("missing on retry", 147),
        ("idle on retry", 153),
        ("cuts on retry", 165),
        ("faster input", 255),
    ] {
        let mut r = shared(mt7922_card().card_policy(FULL_TX));
        let mut s = two_pads(&mut r);
        let start = setup(&mut s, false)?;
        let motion = match case {
            "idle" => Motion::Idle,
            "steady" => Motion::RegularSlow,
            _ => Motion::Delayed,
        };
        assert_eq!(second(&mut s, start, &[motion], true)?, 0);
        let base = start + Duration::from_secs(1);
        for n in 0..=275 {
            let t = base + INTERVAL * n;
            if n == 12 {
                s.r.io.rate = Higher;
            }
            if case == "rejoin" && n == 100 {
                s.clients.0.get_mut(&2).unwrap().last_association = t;
            }
            let moving = match case {
                "idle" => false,
                "steady" => n % 2 == 0,
                "stopped" if n >= 100 => false,
                "idle on retry" if n > 141 => false,
                "faster input" if n > 141 => true,
                _ => matches!(n % 5, 0 | 1 | 3),
            };
            if moving {
                deliver(&mut s, 2, t)?;
            }
            let c = s.clients.0.get_mut(&1).unwrap();
            let signal = if case == "weak" { -57 } else { -54 };
            c.rx_stats.received(c.last_association, t, Some(signal));
            let p = s.r.peers.get_mut(&1).unwrap();
            let periods = if n == 0 {
                3
            } else if case != "clean" && matches!(n, 120 | 125 | 250 | 255)
                || case == "cuts on retry" && matches!(n, 160 | 165)
            {
                13 - p.pending.borrow().len()
            } else {
                1
            };
            for _ in 0..periods {
                p.queue_at(AP, true, &pcm(1), t)?;
            }
            p.respond(&s.r.io, t, true, true)?;
            s.service_playback(t)?;
            let frames = s.r.io.frames.take();
            assert_eq!(frames.len(), 1);
            let done = t + INTERVAL / 2;
            match (case, n) {
                ("missing", 32) | ("missing on retry", 142) => (),
                (_, 12 | 13) | ("lost", 32) | ("negative on retry", 142) => {
                    regressions::status(&mut s, &frames[0], done, false);
                }
                _ => regressions::status(&mut s, &frames[0], done, true),
            }
            let settings = s.playback_settings(done, false);
            assert!(settings.voice.is_none());
            let expected = if n == 12 || (141..end).contains(&n) {
                Higher
            } else {
                Normal
            };
            assert_eq!(settings.rate, expected, "{case} at period {n}");
            s.r.io.rate = settings.rate;
        }
        assert!(s.r.io.changes.borrow().is_empty());
        assert!(s.r.io.stations.borrow().is_empty());
    }
    Ok(())
}
