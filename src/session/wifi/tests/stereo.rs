// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Only measured congestion on a host-managed link can change a generic
//! card's stereo delivery. No timing device or actual radio required.
use super::*;
use crate::audio::INTERVAL;

fn headset() -> io::Result<Peer> {
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup = false;
    p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
    Ok(p)
}

fn pcm(seq: u8) -> Vec<u8> {
    gip::packet(0x60, SYSTEM | 1, seq, &[seq; 1536])
}

fn complete(p: &mut Peer, io: &Recording, now: Instant) {
    let packets = io.frames.take();
    assert_eq!(packets.len(), 1);
    let f = &packets[0];
    assert!(f.len() > 1500);
    let seq = u16::from_le_bytes([f[22], f[23]]);
    p.playback_status(seq, f.len(), true, now);
}

fn attach_stereo(s: &mut Session<Wifi<Recording>>, start: Instant) -> io::Result<()> {
    let mut audio = crate::audio::Audio::new(&[0, 16], (0, 0), start).unwrap();
    audio.tick(start)?;
    audio.control(&[2, 0, 16], start);
    audio.attach_test_pipes(None, Some(std::fs::File::open("/dev/zero")?), start);
    audio.capture(&1536u16.to_le_bytes(), start);
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .entry(1)
        .or_default()
        .audio = Some(audio);
    Ok(())
}

#[test]
fn only_solo_lower_rate_spaces_a_timer_send_and_an_immediate_wake() -> io::Result<()> {
    use PlaybackRate::{Lower, Normal};
    for (rate, multiple, gap_us, hold) in [
        (Lower, false, 400, true),
        (Lower, false, 1500, false),
        // Multiple players already have a separate one millisecond guard.
        (Lower, true, 400, true),
        (Lower, true, 1200, false),
        (Normal, false, 400, false),
    ] {
        let io = Recording {
            policy: mt7922_card().card_policy(FULL_TX),
            fast_playback: true,
            rate,
            ..Default::default()
        };
        let mut p = headset()?;
        let start = Instant::now();
        for n in 0..4 {
            let at = start + INTERVAL * n;
            p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
            p.respond(&io, at, multiple, false)?;
            complete(&mut p, &io, at + INTERVAL / 2);
        }
        let sent = start + INTERVAL * 4;
        p.queue_at(AP, true, &pcm(5), sent)?;
        p.service_stereo(&io, sent, multiple)?;
        assert_eq!(p.audio.get().stereo_assisted, 1);
        let wake = sent + Duration::from_micros(gap_us);
        p.queue_at(AP, true, &pcm(6), wake)?;
        p.respond(&io, wake, multiple, false)?;
        assert_eq!(p.last_seen, wake);
        assert_eq!(p.pending.borrow().len(), usize::from(hold));
        if hold {
            let done = wake + Duration::from_micros(100);
            complete(&mut p, &io, done);
            let next = if multiple {
                sent + Duration::from_millis(1)
            } else {
                done
            };
            p.respond(&io, next, multiple, false)?;
        }
        assert_eq!(p.audio.get().submitted, 6);
        assert_eq!(p.audio.get().dropped(), 0);
    }
    Ok(())
}

#[test]
fn solo_rate_fallback_requires_the_verified_radio_band_and_stream() -> io::Result<()> {
    use PlaybackRate::{Lower, Normal};
    let mut radio = Wifi::new(AP, vec![161, 1], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    let start = Instant::now();
    s.expire_wifi(start)?;
    let card = mt7922_card().card_policy(FULL_TX);
    s.r.io.policy = card;
    s.r.io.fast_playback = true;
    attach_stereo(&mut s, start)?;
    assert!(s.playback_rate_active());
    s.r.io.frames.take();
    for n in 0..=48 {
        let at = start + INTERVAL * n;
        let p = s.r.peers.get_mut(&1).unwrap();
        p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
        p.respond(&s.r.io, at, false, false)?;
        let frames = s.r.io.frames.take();
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        let seq = u16::from_le_bytes([f[22], f[23]]);
        p.playback_status(seq, f.len(), n != 16, at + INTERVAL / 2);
        assert_eq!(
            s.playback_rate(at + INTERVAL / 2),
            if n == 48 { Lower } else { Normal }
        );
    }
    let now = start + INTERVAL * 49;
    for policy in [
        hardware::Device::default().card_policy(FULL_TX),
        mt7922_card().card_policy(TxCapabilities {
            stereo_18_5ghz: false,
            ..FULL_TX
        }),
    ] {
        s.r.io.policy = policy;
        assert_eq!(s.playback_rate(now), Normal);
    }
    s.r.io.policy = card;
    s.r.selected = 1;
    assert_eq!(s.playback_rate(now), Normal);
    s.r.selected = 0;
    s.r.io.rate = Lower;
    assert_eq!(s.playback_rate(now), Lower);
    connect(&mut s, 2, SECOND, 2)?;
    assert_eq!(s.playback_rate(now), Normal);
    s.expire_wifi(Instant::now())?;
    assert_eq!(s.playback_rate(now), Normal);
    Ok(())
}

#[test]
fn native_stereo_fast_driver_keeps_its_exact_wakes_and_deadlines() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, intel_card().card_policy(FULL_TX)] {
        let io = Recording {
            policy,
            ..Default::default()
        };
        // Includes an Intel association that fell back to host delivery.
        let mut p = headset()?;
        let start = Instant::now();
        for n in 0..125 {
            let at = start + INTERVAL * n;
            p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
            p.service_stereo(&io, at, true)?;
            assert!(io.frames.borrow().is_empty());
            p.respond(&io, at + Duration::from_millis(1), true, false)?;
            assert!(p.pending.borrow().is_empty());
            complete(&mut p, &io, at + Duration::from_millis(3));
            assert!(!p.assisting_stereo(at + Duration::from_millis(3)));
        }
        let a = p.audio.get();
        assert_eq!(
            (a.submitted, a.dropped(), a.stereo_acked, a.stereo_assisted),
            (125, 0, 125, 0)
        );
        let at = start + INTERVAL * 125;
        p.queue_at(AP, true, &pcm(126), at)?;
        p.respond(&io, at + INTERVAL * 3, true, false)?;
        assert_eq!(p.audio.get().expired, 1);
        assert!(io.playback_attempts.take().iter().all(|once| !once));
    }
    Ok(())
}

#[test]
fn native_stereo_recovers_missing_wakes_then_returns_to_passive() -> io::Result<()> {
    let io = Recording {
        policy: RadioPolicy::CARD,
        ..Default::default()
    };
    let mut p = headset()?;
    let start = Instant::now();
    // Three pads share the channel. Half the headset uplinks go missing,
    // but confirmed frames are completing in only three milliseconds.
    for n in 0..175 {
        let at = start + INTERVAL * n;
        p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
        if n % 2 == 0 || n >= 125 {
            p.respond(&io, at, true, false)?;
        }
        p.service_stereo(&io, at, true)?;
        if n < 7 && n % 2 != 0 {
            assert!(io.frames.borrow().is_empty());
        } else {
            complete(&mut p, &io, at + Duration::from_millis(3));
        }
        if n == 124 {
            assert!(p.assisting_stereo(at + Duration::from_millis(3)));
            assert_eq!(p.audio.get().stereo_assisted, 59);
        }
    }
    assert!(!p.assisting_stereo(start + INTERVAL * 175));
    assert_eq!(p.audio.get().dropped(), 3);
    assert_eq!(p.audio.get().submitted, 172);
    assert_eq!(p.last_seen, start + INTERVAL * 174);
    Ok(())
}

#[test]
fn occasional_missing_wakes_cost_no_periods_after_a_clean_run() -> io::Result<()> {
    let io = Recording {
        policy: RadioPolicy::CARD,
        ..Default::default()
    };
    let mut p = headset()?;
    let start = Instant::now();
    for n in 0..125 {
        let at = start + INTERVAL * n;
        p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
        let deadline = p.service_stereo(&io, at, true)?;
        assert!(io.frames.borrow().is_empty());
        // Immediately after an assisted send there is no new credit
        // until another real wake has transmitted successfully.
        if n >= 4 && n % 10 != 0 {
            assert_eq!(deadline, Some(at + INTERVAL / 2));
        } else {
            assert_eq!(deadline, None);
        }
        let sent = if n % 10 == 9 {
            let due = deadline.unwrap();
            assert_eq!(p.service_stereo(&io, due, true)?, None);
            assert_eq!(p.last_seen, at - INTERVAL);
            due
        } else {
            // A real wake preempts the timer without waiting even one ms.
            p.respond(&io, at, true, false)?;
            assert_eq!(p.service_stereo(&io, at, true)?, None);
            at
        };
        complete(&mut p, &io, sent + Duration::from_millis(2));
        assert!(p.pending.borrow().is_empty());
        assert!(!p.assisting_stereo(sent + Duration::from_millis(2)));
    }
    let a = p.audio.get();
    assert_eq!((a.submitted, a.dropped(), a.stereo_assisted), (125, 0, 12));
    Ok(())
}

#[test]
fn single_wake_recovery_cannot_clock_itself_or_pass_a_control() -> io::Result<()> {
    for control in [true, false] {
        let io = Recording {
            policy: RadioPolicy::CARD,
            ..Default::default()
        };
        let mut p = headset()?;
        let start = Instant::now();
        for n in 0..4 {
            let at = start + INTERVAL * n;
            p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
            p.respond(&io, at, true, false)?;
            complete(&mut p, &io, at + INTERVAL / 4);
        }
        let at = start + INTERVAL * 4;
        p.queue_at(AP, true, &pcm(5), at)?;
        let due = p.service_stereo(&io, at, true)?.unwrap();
        if control {
            p.queue_at(
                AP,
                true,
                &gip::packet(9, 0, 1, &crate::gamepad::stop_rumble()),
                at,
            )?;
        }
        assert_eq!(p.service_stereo(&io, due, true)?, None);
        if !control {
            complete(&mut p, &io, due + INTERVAL / 4);
            p.queue_at(AP, true, &pcm(6), at + INTERVAL)?;
        }
        assert_eq!(p.service_stereo(&io, due + INTERVAL, true)?, None);
        assert!(io.frames.borrow().is_empty());
        assert_eq!(p.last_seen, start + INTERVAL * 3);
    }
    Ok(())
}

#[test]
fn join_cancels_pending_one_shot_without_a_station_worker() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let start = Instant::now();
    s.expire_wifi(start)?;
    s.r.io.policy = RadioPolicy::CARD;
    assert!(!s.r.stations.replies.supported);
    attach_stereo(&mut s, start)?;
    s.r.io.frames.take();
    let p = s.r.peers.get_mut(&1).unwrap();
    for n in 0..4 {
        let at = start + INTERVAL * n;
        p.queue_at(AP, true, &pcm(n as u8 + 1), at)?;
        p.respond(&s.r.io, at, true, false)?;
        complete(p, &s.r.io, at + INTERVAL / 4);
    }
    let now = start + INTERVAL * 4;
    p.queue_at(AP, true, &pcm(5), now)?;
    let due = s.service_playback(now)?.unwrap();
    s.r.peers.get_mut(&2).unwrap().setup = true;
    assert_eq!(s.service_playback(due)?, None);
    assert!(s.r.io.frames.borrow().is_empty());
    let p = s.r.peers.get_mut(&1).unwrap();
    p.respond(&s.r.io, due, true, false)?;
    complete(p, &s.r.io, due + INTERVAL / 4);
    assert_eq!(p.audio.get().stereo_assisted, 0);
    Ok(())
}

#[test]
fn native_stereo_requires_live_host_feedback() -> io::Result<()> {
    for (policy, delivery, split) in [
        (
            RadioPolicy::REFERENCE,
            ControllerDelivery::HostManaged,
            false,
        ),
        (
            intel_43f0().card_policy(FULL_TX),
            ControllerDelivery::HostManaged,
            false,
        ),
        (
            intel_card().card_policy(FULL_TX),
            ControllerDelivery::DriverUapsd,
            false,
        ),
        (RadioPolicy::CARD, ControllerDelivery::HostManaged, true),
    ] {
        let io = Recording {
            policy,
            ..Default::default()
        };
        let mut p = headset()?;
        p.delivery = delivery;
        let now = Instant::now();
        p.queue_at(AP, true, &pcm(1), now)?;
        p.respond(&io, now, true, split)?;
        complete(&mut p, &io, now + Duration::from_millis(2));
        assert_eq!(p.stereo_endpoint(), None);
        assert_eq!(p.audio.get().stereo_acked, 0);
    }
    Ok(())
}

#[test]
fn generic_stereo_reports_need_matching_padding_and_a_live_session() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let start = Instant::now();
    s.expire_wifi(start)?;
    s.r.io.policy = RadioPolicy::CARD;
    assert!(!s.r.stations.replies.supported);
    s.r.io.frames.take();
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(1), start)?;
    p.respond(&s.r.io, start, true, false)?;
    let frame = &s.r.io.frames.take()[0];
    // Radiotap FLAGS, alignment, TX_FLAGS and a 32-bit aligned MPDU
    // payload followed by FCS. No guessing padding from total length.
    let mut report = vec![0, 0, 12, 0, 2, 128, 0, 0, 0x30, 0, 0, 0];
    report.extend(&frame[..26]);
    report.extend([0xaa, 0xbb]);
    report.extend(&frame[26..]);
    report.extend([1, 2, 3, 4]);
    let at = start + INTERVAL;
    for flags in [0, 0x10, 0x20] {
        let mut bad = report.clone();
        bad[8] = flags;
        s.wifi_packet(&mut bad, at)?;
    }
    s.r.wake_timing = recovery::Mode::Fixed;
    s.wifi_packet(&mut report, at)?;
    s.r.wake_timing = recovery::Mode::Automatic;
    s.pair.start(at);
    s.wifi_packet(&mut report, at)?;
    s.pair.close();
    s.r.split = true;
    s.wifi_packet(&mut report, at)?;
    s.r.split = false;
    assert_eq!(s.r.peers[&1].audio.get().stereo_acked, 0);
    s.wifi_packet(&mut report, at)?;
    s.wifi_packet(&mut report, at)?;
    assert_eq!(s.r.peers[&1].audio.get().stereo_acked, 1);
    assert_eq!(s.r.peers[&1].last_seen, start);
    // The endpoint disappeared. No queued status can carry it over
    // into the next accessory in that slot.
    assert_eq!(s.r.peers[&1].stereo_endpoint(), Some(1));
    s.service_playback(at)?;
    assert_eq!(s.r.peers[&1].stereo_endpoint(), None);
    Ok(())
}

#[test]
fn missing_feedback_softens_actual_cuts_without_delaying_a_wake() -> io::Result<()> {
    let io = Recording {
        policy: RadioPolicy::CARD,
        ..Default::default()
    };
    // Both a shared wake dropping one of two periods and a full
    // three-period queue with no wake can cut a stereo waveform.
    for shared in [true, false] {
        let mut p = headset()?;
        let start = Instant::now();
        p.queue_at(AP, true, &pcm(1), start)?;
        p.respond(&io, start, shared, false)?;
        io.frames.take();
        let count = if shared { 2 } else { 4 };
        for n in 1..=count {
            let bytes = if n == 1 {
                [0x00, 0x80, 0xff, 0x7f]
            } else {
                [0xff, 0x7f, 0x00, 0x80]
            };
            let data = gip::packet(0x60, SYSTEM | 1, n as u8 + 1, &bytes.repeat(384));
            p.queue_at(AP, true, &data, start + INTERVAL * n)?;
        }
        let now = start + INTERVAL * count;
        assert!(!p.assisting_stereo(now));
        assert_eq!(p.pending.borrow().len(), if shared { 2 } else { 3 });
        p.service_stereo(&io, now, shared)?;
        assert!(io.frames.borrow().is_empty());
        p.respond(&io, now, shared, false)?;
        let mut sent = io.frames.take();
        assert_eq!(sent.len(), 1);
        let (h, b) = sent[0].split_first_chunk_mut::<26>().unwrap();
        let key = ccmp::Key::new(&[9; 16], 1)?;
        let (packet, rest) = gip::Frame::decode(key.open(h, b).unwrap().1).unwrap();
        assert!(rest.is_empty());
        assert_eq!(packet.sequence, 3);
        assert_eq!(&packet.payload[..4], &[0, 128, 255, 127]);
        assert_eq!(&packet.payload[384..], &[255, 127, 0, 128].repeat(288));
        assert_eq!(p.audio.get().superseded, 1);
        assert_eq!(p.audio.get().stereo_assisted, 0);
    }
    Ok(())
}
