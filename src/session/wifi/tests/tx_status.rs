// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn shared_card_times_empty_status_without_granting_a_wake() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, mt7922_card().card_policy(FULL_TX)] {
        let mut radio = Wifi::new(
            AP,
            vec![44],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        radio.shared = true;
        radio.wake_timing = recovery::Mode::Cold;
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let start = Instant::now();
        let ms = Duration::from_millis;
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), start)?;
        for n in 1..=12 {
            let at = start + ms(n * 8);
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
            let frames = s.r.io.frames.take();
            let Some(null) = frames.last().filter(|frame| frame[0] == 0xc8) else {
                continue;
            };
            let mut status = vec![0, 0, 11, 0, 0, 0x80, 2, 0, 0, 0, 0];
            status.extend_from_slice(null);
            s.wifi_packet(&mut status, at + ms(3))?;
            s.wifi_packet(&mut status, at + ms(4))?;
            assert_eq!(s.r.peers[&1].last_seen, at);
            assert!(s.r.io.frames.borrow().is_empty());
        }
        let p = s.r.peers.get_mut(&1).unwrap();
        assert!(!p.setup_recovery && !p.every_wake());
        assert_eq!(p.recovery.next_poll(ms(8)), Some(ms(6)));
    }
    Ok(())
}

#[test]
fn missed_encryption_reply_retries_once_without_restarting_discovery() -> io::Result<()> {
    check_encryption_retry(RadioPolicy::REFERENCE, &[])
}

#[test]
fn encryption_feedback_retries_padded_slim_failure_once_without_restarting_discovery()
-> io::Result<()> {
    check_encryption_retry(receiver("02fe").receiver_policy(42, 42)?, &[0; 4])
}

fn check_encryption_retry(policy: RadioPolicy, padding: &[u8]) -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![44],
        Recording {
            policy,
            ..Recording::default()
        },
    );
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    let associated = s.clients.0[&1].last_association;
    let pending = |peer: &Peer| {
        peer.pending
            .borrow()
            .iter()
            .map(|c| c.frame.clone())
            .collect::<Vec<_>>()
    };
    let queued = pending(&s.r.peers[&1]);
    let sequence = s.r.peers[&1].sequence.get();
    s.r.io.frames.borrow_mut().clear();

    // The radio reports the miss after Xax has switched to protected Identify.
    let mut missed = encryption_status(FIRST, false);
    missed.extend(padding);
    s.wifi_packet(&mut missed, associated - Duration::from_millis(1))?;
    let mut other = encryption_status(SECOND, false);
    other.extend(padding);
    s.wifi_packet(&mut other, Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    for _ in 0..3 {
        s.wifi_packet(&mut missed, Instant::now())?;
    }
    assert_eq!(
        *s.r.io.frames.borrow(),
        [wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM)]
    );
    assert_eq!(pending(&s.r.peers[&1]), queued);
    assert_eq!(s.r.peers[&1].sequence.get(), sequence);
    assert!(s.clients.0[&1].awaiting_discovery());
    assert!(!s.clients.0[&1].input_ready());

    drain(&mut s, 1)?;
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &identify), Instant::now())?;
    drain(&mut s, 1)?;
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &input), Instant::now())?;
    assert!(s.clients.0[&1].input_ready());
    assert_eq!(s.clients.0[&1].last_association, associated);
    Ok(())
}

#[test]
fn missed_encryption_reply_is_isolated_to_the_starting_controller() -> io::Result<()> {
    for (product, firmware, length) in [
        (0x02d1, [1, 1, 279, 2], 14),
        (0x02d1, [1, 1, 279, 3], 14),
        (0x02dd, [1, 1, 279, 2], 14),
        (0x02e3, [2, 3, 0, 0], 29),
        // Standard gamepad descriptor under the Adaptive Controller ID.
        (0x0b0a, [1, 0, 0, 0], 14),
    ] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 7)?;
        let identity = hello(0, 0x045e, product, firmware);
        let blob = metadata::gamepad_example((firmware[0], firmware[1]), length, false);
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 2, SECOND, 9, 1, &identity, &identify)?;
        miss_then_ack(&mut s, SECOND)?;
        let other_input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 7, 3, &other_input), Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
        drain(&mut s, 2)?;
        s.wifi_packet(&mut encrypted(SECOND, 9, 1, &identify), Instant::now())?;
        drain(&mut s, 2)?;
        let input = gip::packet(0x20, 0, 1, &vec![0; usize::from(length)]);
        s.wifi_packet(&mut encrypted(SECOND, 9, 2, &input), Instant::now())?;
        assert_eq!(s.snapshot(Instant::now()).connected, 2);
    }
    Ok(())
}

#[test]
fn missed_encryption_reply_preserves_class_configuration_and_input() -> io::Result<()> {
    // Model each class as a primary controller with an installed key.
    for (class, size, extra, response, config) in [
        (
            "Windows.Xbox.Input.NavigationController",
            2,
            &[][..],
            0,
            &[][..],
        ),
        (
            "Microsoft.Xbox.Input.Wheel",
            17,
            &[(10, 3, 8), (0x21, 11, 16)],
            0x21,
            &[12, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            "Microsoft.Xbox.Input.FlightStick",
            43,
            &[(0, 4, 0x20)],
            0,
            &[6, 4, 2, 9],
        ),
        (
            "Microsoft.Xbox.Input.ArcadeStick",
            22,
            &[(10, 3, 8), (0x21, 4, 16)],
            0x21,
            &[16, 0, 0, 12],
        ),
    ] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let identity = hello(0, 0xfade, 0x24, [1, 0, 4, 2]);
        let messages = [&[(0x20, size, 16)][..], extra].concat();
        let blob = metadata::class_example(class, &[], &[], &messages);
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 1, FIRST, 9, 2, &identity, &identify)?;
        miss_then_ack(&mut s, FIRST)?;
        drain(&mut s, 1)?;
        s.wifi_packet(&mut encrypted(FIRST, 9, 1, &identify), Instant::now())?;
        if !config.is_empty() {
            assert!(s.clients.0[&1].endpoints[&0].config.is_some());
            drain(&mut s, 1)?;
            let setup = gip::packet(response, 0, 3, config);
            s.wifi_packet(&mut encrypted(FIRST, 9, 2, &setup), Instant::now())?;
        }
        drain(&mut s, 1)?;
        let input = gip::packet(0x20, 0, 4, &vec![0; usize::from(size)]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 3, &input), Instant::now())?;
        assert!(s.clients.0[&1].endpoints[&0].input_seen, "{class}");
    }
    Ok(())
}

#[test]
fn only_submitted_duplicate_confirmations_supersede_the_original_reply() -> io::Result<()> {
    for rejected in [false, true] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        s.r.io.frames.borrow_mut().clear();
        s.r.io.error.set(rejected.then_some(nix::libc::EBUSY));
        s.wifi_packet(
            &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
            Instant::now(),
        )?;
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(!rejected));
        s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
        assert_eq!(
            *s.r.io.frames.borrow(),
            [wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM)]
        );
    }
    Ok(())
}

#[test]
fn rejected_encryption_retry_waits_for_a_new_controller_request() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    s.r.io.frames.borrow_mut().clear();
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
    assert!(s.r.io.error.get().is_none());
    s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(
        &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
        Instant::now(),
    )?;
    s.wifi_packet(&mut encryption_status(FIRST, false), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    Ok(())
}

#[test]
fn ack_or_protected_traffic_suppresses_late_encryption_failures() -> io::Result<()> {
    check_late_failure(RadioPolicy::REFERENCE, &[])
}

#[test]
fn encryption_feedback_suppresses_late_padded_slim_failures() -> io::Result<()> {
    check_late_failure(receiver("02fe").receiver_policy(42, 42)?, &[0; 4])
}

fn check_late_failure(policy: RadioPolicy, padding: &[u8]) -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![44],
        Recording {
            policy,
            ..Recording::default()
        },
    );
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    begin_protected_discovery(&mut s, 2, SECOND, 7)?;
    s.wifi_packet(&mut encryption_status(FIRST, true), Instant::now())?;
    // Even a partial protected Identify proves the controller switched.
    let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
    s.wifi_packet(&mut encrypted(SECOND, 7, 1, &chunk), Instant::now())?;
    assert!(s.clients.0[&2].awaiting_discovery());
    s.r.io.frames.borrow_mut().clear();
    for mac in [FIRST, SECOND] {
        let mut failed = encryption_status(mac, false);
        failed.extend(padding);
        s.wifi_packet(&mut failed, Instant::now())?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    Ok(())
}

fn pairing_report(cookie: u64, sequence: u16, acked: bool) -> feedback::Report {
    feedback::Report {
        peer: FIRST,
        cookie,
        reply: Reply::Pairing(frames::PairingTx {
            sequence,
            rate_500kbps: None,
            retries: None,
        }),
        acked,
    }
}

#[test]
fn pairing_feedback_requires_the_current_peer_cookie_and_invitation() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
    s.start_pairing(now)?;
    s.wifi_packet(&mut request, now)?;
    let stale = pairing_report(s.r.io.cookie.get(), 11, true);
    s.start_pairing(now)?;
    s.wifi_packet(&mut request, now)?;
    let first = pairing_report(s.r.io.cookie.get(), 12, false);
    let deadline = s.pair.until;
    for ignored in [
        stale,
        feedback::Report {
            peer: SECOND,
            ..first
        },
        feedback::Report {
            reply: Reply::Encryption,
            ..first
        },
        pairing_report(first.cookie + 1, 12, false),
    ] {
        s.wifi_status(ignored, now)?;
    }
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (1, 0));
    assert!(!s.r.delivery.acknowledged);
    s.wifi_status(first, now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
    let second = pairing_report(s.r.io.cookie.get(), 13, true);
    s.wifi_status(pairing_report(first.cookie, 19, false), now)?;
    s.wifi_status(first, now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
    s.wifi_status(second, now)?;
    assert!(s.r.delivery.acknowledged);
    assert!(s.pair.retry_beacon.is_none());
    s.wifi_packet(&mut request, now)?;
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.pair.until, deadline);
    assert!(s.r.peers.is_empty());
    Ok(())
}

#[test]
fn pairing_feedback_from_both_paths_never_spends_two_retries() -> io::Result<()> {
    for monitor_first in [true, false] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        let first = pairing_report(s.r.io.cookie.get(), 123, false);
        if monitor_first {
            s.wifi_packet(&mut pairing_status(FIRST, 123, false), now)?;
        }
        s.wifi_status(first, now)?;
        s.wifi_packet(&mut pairing_status(FIRST, 123, false), now)?;
        assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
        assert!(s.r.io.stations.borrow().is_empty());
        assert_eq!(s.r.io.monitor_retries.get(), 1);
        s.wifi_packet(&mut pairing_status(FIRST, 124, false), now)?;
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        s.wifi_status(pairing_report(s.r.io.cookie.get(), 125, true), now)?;
        assert!(s.r.delivery.acknowledged);
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
        assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (3, 2));
    }
    Ok(())
}

#[test]
fn pairing_feedback_can_confirm_a_new_ap_failure_after_a_monitor_miss() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    let first = s.r.io.cookie.get();
    s.wifi_packet(&mut pairing_status(FIRST, 10, false), now)?;
    let retry = s.r.io.cookie.get();
    assert_ne!(first, retry);
    s.wifi_status(pairing_report(first, 0, false), now)?;
    assert_eq!(s.r.delivery.missed, 1);
    s.wifi_status(pairing_report(retry, 11, false), now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 2));
    Ok(())
}

#[test]
fn pairing_feedback_with_different_driver_sequences_is_inconclusive() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_status(pairing_report(s.r.io.cookie.get(), 0, false), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 123, false), now)?;
    assert_eq!((s.r.delivery.sent, s.r.delivery.missed), (2, 1));
    assert!(s.r.io.stations.borrow().is_empty());
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    s.wifi_status(pairing_report(s.r.io.cookie.get(), 123, true), now)?;
    assert!(!s.r.delivery.acknowledged);
    Ok(())
}

#[test]
fn encryption_feedback_can_retry_only_the_pending_confirm_once() -> io::Result<()> {
    for acked in [true, false] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        let report = feedback::Report {
            peer: FIRST,
            cookie: s.r.io.cookie.get(),
            reply: Reply::Encryption,
            acked,
        };
        begin_protected_discovery(&mut s, 2, SECOND, 8)?;
        s.r.io.frames.borrow_mut().clear();
        let now = Instant::now();
        s.wifi_status(
            feedback::Report {
                peer: SECOND,
                ..report
            },
            now,
        )?;
        s.wifi_status(
            feedback::Report {
                cookie: s.r.io.cookie.get(),
                ..report
            },
            now,
        )?;
        assert!(s.r.io.frames.borrow().is_empty());
        s.wifi_status(report, now)?;
        s.wifi_status(report, now)?;
        s.wifi_packet(&mut encryption_status(FIRST, false), now)?;
        let frames = s.r.io.frames.borrow();
        if acked {
            assert!(frames.is_empty());
        } else {
            assert_eq!(
                *frames,
                [wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM)]
            );
        }
        assert!(matches!(
            s.r.peers[&2].encryption_reply.get(),
            EncryptionReply::AwaitingAck(_)
        ));
    }
    Ok(())
}
