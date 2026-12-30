// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

fn pulse(seq: u8, level: u8, length: u8) -> Vec<u8> {
    gip::packet(9, 0, seq, &[0, 15, 0, 0, level, level, length, 0, 0])
}

#[test]
fn rapid_motor_refreshes_leave_input_live_and_restore_the_station() -> io::Result<()> {
    for policy in [mt7922_card().card_policy(FULL_TX), RadioPolicy::CARD] {
        let mut r = radio(policy);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let start = two_pads(&mut s, [230, 5500])?;
        s.r.wake_timing = recovery::Mode::Automatic;
        update(&mut s, start)?;
        let _speaker = start_headset(&mut s, &mut 3, 16, start)?;
        s.r.io.fast_playback = policy.fixed_stereo[1];
        s.r.io.frames.take();
        let mut motors = 0;
        let mut optional = 0;
        let mut outstanding = None;
        // Keep offering stereo, with delayed successful completions and
        // another period waiting. A generic card must first see pressure.
        for n in 0..=180u64 {
            let now = start + Duration::from_millis(64 + n * 8);
            let p = s.r.peers.get_mut(&1).unwrap();
            if n == 0 || n % 2 == 1 {
                let audio = gip::packet(0x60, SYSTEM | 1, n as u8 + 1, &[0; 1536]);
                p.queue_at(AP, true, &audio, now)?;
            }
            if let Some((seq, len)) = outstanding.take() {
                p.playback_status(seq, len, true, now + Duration::from_millis(5));
            } else {
                p.respond(&s.r.io, now, true, false)?;
                let sent = s.r.io.frames.take();
                assert_eq!(sent.len(), 1, "period {n}");
                let f = &sent[0];
                let seq = u16::from_le_bytes([f[22], f[23]]);
                outstanding = Some((seq, f.len()));
                s.service_playback(now)?;
            }
            let at = now + Duration::from_millis(7);
            // Forty identical 120 ms requests at 24 ms intervals.
            if (12..132).contains(&n) && n % 3 == 0 {
                s.r.peers[&2].queue_at(AP, true, &pulse(n as u8, 26, 12), at)?;
            }
            update(&mut s, at)?;
            let pad = &s.r.peers[&2];
            if n == 11 || n == 180 {
                assert!(pad.route.installed);
            }
            if n == 13 {
                assert!(pad.motor_handoff(at).is_some());
            }
            let before = s.clients.0[&2].rx_stats.report_count();
            let input = gip::packet(0x20, 0, n as u8 + 2, &[1; 14]);
            s.wifi_packet(&mut encrypted(SECOND, 2, n + 4, &input), at)?;
            assert_eq!(s.clients.0[&2].rx_stats.report_count(), before + 1);
            for frame in s.r.io.frames.take() {
                if frame[0] == 0x88 {
                    motors += 1;
                } else if (12..132).contains(&n) {
                    optional += 1;
                }
            }
        }
        assert!((11..=16).contains(&motors), "{motors}");
        assert!(optional < 20, "{optional}");
        assert!(s.r.io.changes.borrow().is_empty());
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn queued_data_controls_and_motor_patterns_keep_their_wakes() -> io::Result<()> {
    let radio = Recording::default();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let input = gip::packet(0x20, 0, 3, &[1; 14]);
    for case in [
        "more data",
        "control",
        "tap",
        "delay",
        "repeat",
        "ack",
        "accessory",
        "trigger",
        "stop",
    ] {
        let mut p = Peer::new(AP, SECOND, ControllerDelivery::HostManaged);
        p.key = Some(ccmp::Key::new(&[2; 16], 1)?);
        p.setup = false;
        p.route.enabled = true;
        p.route.shared_stereo = true;
        p.share_rumble(true);
        p.queue_at(AP, true, &pulse(1, 25, 8), start)?;
        p.respond(&radio, start, true, false)?;
        assert_eq!(radio.frames.take().len(), 1);
        p.respond_to(&radio, at(8), true, false, &input)?;
        assert!(radio.frames.take().is_empty());
        p.more_data = true;
        p.respond_to(&radio, at(16), true, false, &input)?;
        assert_eq!(radio.frames.take()[0][0], 0xc8);
        p.more_data = case == "more data";
        let mut next = pulse(2, 25, 12);
        match case {
            "tap" => next[10] = 7,
            "delay" => next[11] = 1,
            "repeat" => next[12] = 1,
            "ack" => next[1] = gip::ACME,
            "accessory" => next[1] = 1,
            "trigger" => next[6] = 1,
            "stop" => {
                p.queue_at(AP, true, &next, at(18))?;
                p.respond(&radio, at(18), true, false)?;
                assert!(radio.frames.take().is_empty());
                next = pulse(3, 0, 0);
            }
            _ => (),
        }
        p.queue_at(AP, true, &next, at(20))?;
        if case == "control" {
            p.queue_at(AP, true, &gip::packet(5, SYSTEM, 1, &[1]), at(21))?;
        }
        p.respond(&radio, at(24), true, false)?;
        let frames = radio.frames.take();
        assert_eq!(frames.len(), 1, "{case}");
        assert_eq!(frames[0][0], 0x88);
        assert_eq!(p.pending.borrow().len(), usize::from(case == "control"));
    }
    Ok(())
}

#[test]
fn only_successful_overlapping_effects_can_hold_a_renewal() -> io::Result<()> {
    let radio = Recording::default();
    let mut p = Peer::new(AP, SECOND, ControllerDelivery::HostManaged);
    p.key = Some(ccmp::Key::new(&[2; 16], 1)?);
    p.setup = false;
    p.share_rumble(true);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let sent = |expected: Vec<u8>| -> io::Result<()> {
        let mut frames = radio.frames.take();
        assert_eq!(frames.len(), 1);
        let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
        assert_eq!(
            ccmp::Key::new(&[2; 16], 1)?.open(header, body).unwrap().1,
            expected
        );
        Ok(())
    };
    p.queue_at(AP, true, &pulse(1, 25, 12), start)?;
    radio.error.set(Some(nix::libc::ENOBUFS));
    p.respond(&radio, start, true, false)?;
    p.queue_at(AP, true, &pulse(2, 25, 12), at(10))?;
    p.respond(&radio, at(10), true, false)?;
    sent(pulse(2, 25, 12))?;
    p.queue_at(AP, true, &pulse(3, 25, 12), at(30))?;
    p.respond(&radio, at(30), true, false)?;
    assert!(radio.frames.borrow().is_empty());
    // A later renewal supersedes the held one. The previous effect
    // ends at 130 ms. Start trying at 82 ms and retry a busy write.
    p.queue_at(AP, true, &pulse(4, 25, 12), at(50))?;
    p.respond(&radio, at(81), true, false)?;
    assert!(radio.frames.borrow().is_empty());
    radio.error.set(Some(nix::libc::ENOBUFS));
    p.respond(&radio, at(82), true, false)?;
    assert!(radio.error.get().is_none());
    p.respond(&radio, at(100), true, false)?;
    sent(pulse(4, 25, 7))?;
    // A change, a shorter deadline, a stop and a new onset are immediate.
    for (ms, effect) in [
        (110, pulse(5, 40, 20)),
        (120, pulse(6, 40, 12)),
        (130, pulse(7, 0, 0)),
        (140, pulse(8, 40, 12)),
    ] {
        p.queue_at(AP, true, &effect, at(ms))?;
        p.respond(&radio, at(ms), true, false)?;
        sent(effect)?;
    }
    p.queue_at(AP, true, &pulse(9, 40, 12), at(150))?;
    p.respond(&radio, at(150), true, false)?;
    assert!(radio.frames.borrow().is_empty());
    p.respond(&radio, at(270), true, false)?;
    assert!(p.pending.borrow().is_empty());
    assert!(radio.frames.borrow().iter().all(|f| f[0] == 0xc8));
    Ok(())
}
