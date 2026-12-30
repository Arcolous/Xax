// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Two or three real session clients, a recording radio and simulated time.
//! Keep the card's actual completion times independent of the input schedule.
use super::*;

mod regressions;
mod split;

type Sim<'a> = Session<'a, Wifi<Recording>>;
const THIRD: Mac = [0x7e, 8, 9, 10, 11, 12];

fn setup(s: &mut Sim<'_>, three: bool) -> io::Result<Instant> {
    connect(s, 1, FIRST, 1)?;
    connect(s, 2, SECOND, 2)?;
    if three {
        connect(s, 3, THIRD, 3)?;
    }
    let t = Instant::now();
    s.expire_wifi(t)?;
    attach_stereo(s, t)?;
    s.r.io.frames.take();
    // Qualify ordinary generic stereo recovery with four successful
    // completions, the first three delayed with another period waiting.
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(1), t)?;
    for n in 0..4 {
        let at = t + INTERVAL * 2 * n;
        p.respond(&s.r.io, at, true, s.r.split)?;
        if n != 3 {
            p.queue_at(AP, true, &pcm(2 + n as u8), at + INTERVAL)?;
        }
        complete(p, &s.r.io, at + Duration::from_millis(13));
    }
    let start = t + INTERVAL * 8;
    assert!(p.assisting_stereo(start));
    s.service_playback(start)?;
    Ok(start)
}

#[derive(Clone, Copy)]
enum Motion {
    Fast,
    Delayed,
    Idle,
    RegularSlow,
    Slow25,
    Stalled5,
}

fn input(s: &mut Sim<'_>, id: u8, t: Instant) -> io::Result<()> {
    deliver(s, id, t)?;
    s.service_playback(t)?;
    Ok(())
}

fn deliver(s: &mut Sim<'_>, id: u8, t: Instant) -> io::Result<()> {
    let c = &s.clients.0[&id];
    let reports = c.rx_stats.report_count();
    let data = gip::packet(0x20, 0, (reports % 255) as u8 + 1, &[1; 14]);
    s.wifi_packet(&mut encrypted(c.mac, id, reports + 2, &data), t)?;
    assert_eq!(s.clients.0[&id].rx_stats.report_count(), reports + 1);
    s.clients
        .0
        .get_mut(&id)
        .unwrap()
        .rx_stats
        .set_test_report_time(t);
    s.r.io.frames.take();
    Ok(())
}

// Over one second, offer 25 opportunities to use the second driver slot.
// Each withheld period should leave on the matching status a millisecond
// later. Process input between these events and check delivery immediately.
fn second(s: &mut Sim<'_>, start: Instant, pads: &[Motion], overlap: bool) -> io::Result<usize> {
    window(s, start, pads, if overlap { 9 } else { 4 }, 12)
}

fn window(
    s: &mut Sim<'_>,
    start: Instant,
    pads: &[Motion],
    first_ack: u64,
    second_ack: u64,
) -> io::Result<usize> {
    let mut held = 0;
    let initial = s.r.peers[&1].audio.get();
    for n in 0..25 {
        let mut frames = std::collections::VecDeque::new();
        for ms in [
            0, 1, 4, 8, 9, second_ack, 17, 20, 22, 24, 25, 28, 32, 33, 36,
        ] {
            let t = start + Duration::from_millis(40 * n + ms);
            if [0, 8, 20, 24, 32].contains(&ms) {
                let p = s.r.peers.get_mut(&1).unwrap();
                p.queue_at(AP, true, &pcm((p.audio.get().submitted % 255) as u8 + 1), t)?;
                p.respond(&s.r.io, t, true, s.r.split)?;
                let sent = s.r.io.frames.take();
                if sent.is_empty() {
                    assert_eq!(ms, 8);
                    held += 1;
                }
                frames.extend(sent);
            }
            for (i, motion) in pads.iter().enumerate() {
                let moving = match motion {
                    Motion::Fast => ms % 8 == 1,
                    Motion::Delayed => matches!(ms, 1 | 9 | 25),
                    Motion::RegularSlow => (40 * n + ms) % 16 == 1,
                    Motion::Idle => false,
                    Motion::Slow25 => ms == 1,
                    Motion::Stalled5 => ms == 1 && n % 5 == 0,
                };
                if moving {
                    input(s, i as u8 + 2, t)?;
                }
            }
            if [first_ack, second_ack, 22, 28, 36].contains(&ms) {
                let frame = frames.pop_front().unwrap();
                let seq = u16::from_le_bytes([frame[22], frame[23]]);
                s.r.peers
                    .get_mut(&1)
                    .unwrap()
                    .playback_status(seq, frame.len(), true, t);
            }
            s.service_playback(t)?;
            frames.extend(s.r.io.frames.take());
        }
        assert!(frames.is_empty());
    }
    let a = s.r.peers[&1].audio.get();
    assert_eq!(a.submitted - initial.submitted, 125);
    assert_eq!(a.stereo_acked - initial.stereo_acked, 125);
    assert_eq!(a.dropped(), initial.dropped());
    s.service_playback(start + Duration::from_secs(1))?;
    Ok(held)
}

fn radio() -> Wifi<Recording> {
    let mut r = Wifi::new(AP, vec![44], Recording::default());
    r.io.policy = hardware::Device::default().card_policy(TxCapabilities::default());
    r
}

fn two_pads(r: &mut Wifi<Recording>) -> Sim<'_> {
    Session::new(r, false, Instant::now(), Bonds::fixture([FIRST, SECOND]))
}

#[test]
fn motor_renewal_needs_live_stereo_but_no_station_or_card_preset() -> io::Result<()> {
    let intel = intel_card().card_policy(TxCapabilities {
        ap_uapsd: false,
        ..FULL_TX
    });
    for mut r in [
        radio(),
        split::shared(intel),
        split::shared(mt7922_card().card_policy(FULL_TX)),
    ] {
        let mut s = two_pads(&mut r);
        let start = setup(&mut s, false)?;
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!s.r.stations.replies.supported);
        let split = s.r.split;
        let motor = |seq| gip::packet(9, 0, seq, &[0, 15, 0, 0, 26, 26, 12, 0, 0]);
        let pad = s.r.peers.get_mut(&2).unwrap();
        pad.queue_at(AP, true, &motor(1), start)?;
        pad.respond(&s.r.io, start, true, split)?;
        assert_eq!(s.r.io.frames.take().len(), 1);
        pad.queue_at(AP, true, &motor(2), at(25))?;
        pad.respond(&s.r.io, at(25), true, split)?;
        assert!(s.r.io.frames.take().is_empty());
        assert!(pad.motor_handoff(at(25)).is_none());
        input(&mut s, 2, at(30))?;

        // A headset unplug ends the hold before the next real wake.
        s.clients.0.get_mut(&1).unwrap().endpoints.remove(&1);
        s.service_playback(at(35))?;
        let pad = s.r.peers.get_mut(&2).unwrap();
        pad.respond(&s.r.io, at(40), true, split)?;
        assert_eq!(s.r.io.frames.take().len(), 1);
        pad.queue_at(AP, true, &motor(3), at(50))?;
        pad.respond(&s.r.io, at(50), true, split)?;
        assert_eq!(s.r.io.frames.take().len(), 1);
        assert!(s.r.io.changes.borrow().is_empty());
        assert!(s.r.io.stations.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn unknown_card_only_keeps_a_proven_input_improvement() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    assert!(!s.r.stations.replies.supported);
    let start = setup(&mut s, false)?;
    for (n, (motion, overlap, expected)) in (0..).zip([
        (Motion::Fast, true, 0),
        (Motion::Idle, true, 0),
        (Motion::RegularSlow, true, 0),
        (Motion::Delayed, false, 0),
        (Motion::Delayed, true, 0),
        (Motion::Fast, true, 25),
        (Motion::Fast, true, 25),
        (Motion::Delayed, true, 25),
        (Motion::Delayed, true, 0),
        (Motion::Fast, true, 0),
    ]) {
        let at = start + Duration::from_secs(n);
        assert_eq!(
            second(&mut s, at, &[motion], overlap)?,
            expected,
            "window {n}"
        );
    }
    assert!(s.r.io.changes.borrow().is_empty());
    assert!(s.r.io.stations.borrow().is_empty());
    Ok(())
}

fn trial(s: &mut Sim<'_>) -> io::Result<Instant> {
    let start = setup(s, false)?;
    assert_eq!(second(s, start, &[Motion::Delayed], true)?, 0);
    Ok(start + Duration::from_secs(1))
}

#[test]
fn one_faster_pad_cannot_mask_another_slowing_down() -> io::Result<()> {
    use Motion::{Delayed, Fast};
    let mut r = radio();
    r.shared = true;
    r.io.policy = intel_card().card_policy(TxCapabilities {
        ap_uapsd: false,
        ..FULL_TX
    });
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND, THIRD]),
    );
    let start = setup(&mut s, true)?;
    let mut run =
        |n, inputs: [Motion; 2]| second(&mut s, start + Duration::from_secs(n), &inputs, true);
    assert_eq!(run(0, [Delayed, Fast])?, 0);
    assert_eq!(run(1, [Fast, Fast])?, 25);
    assert_eq!(run(2, [Fast, Delayed])?, 25);
    assert_eq!(run(3, [Fast, Fast])?, 0);
    Ok(())
}

#[test]
fn playback_errors_and_stale_or_late_feedback_restore_normal_wakes() -> io::Result<()> {
    for (delay, ack, skip) in [
        (3, true, true),
        (4, false, false),
        (16, true, false),
        (41, true, false),
    ] {
        let mut r = radio();
        let mut s = two_pads(&mut r);
        let t = trial(&mut s)?;
        let p = s.r.peers.get_mut(&1).unwrap();
        p.queue_at(AP, true, &pcm(1), t)?;
        p.respond(&s.r.io, t, true, false)?;
        let frame = s.r.io.frames.take().pop().unwrap();
        let seq = u16::from_le_bytes([frame[22], frame[23]]);
        let done = t + Duration::from_millis(delay);
        if skip {
            p.audio.get_mut().expired += 1;
        }
        p.playback_status(seq, frame.len(), ack, done);
        s.service_playback(done)?;
        assert_eq!(
            second(&mut s, done + INTERVAL, &[Motion::Fast], true)?,
            0,
            "delay {delay}"
        );
    }
    Ok(())
}

#[test]
fn include_the_extra_host_wait_even_when_all_acknowledgments_arrive() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    let t = trial(&mut s)?;
    // 25 packets take 2 ms longer apiece. Only 1 ms of each increase
    // shows up in the driver, and no completion takes as long as 16 ms.
    assert_eq!(window(&mut s, t, &[Motion::Fast], 9, 14)?, 25);
    assert_eq!(
        second(&mut s, t + Duration::from_secs(1), &[Motion::Fast], true)?,
        0
    );
    Ok(())
}

#[test]
fn losing_continuous_input_ends_the_trial_early() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    let t = trial(&mut s)?;
    assert!((1..=3).contains(&second(&mut s, t, &[Motion::Idle], true)?));
    assert_eq!(
        second(&mut s, t + Duration::from_secs(1), &[Motion::Fast], true)?,
        0
    );
    Ok(())
}

#[test]
fn new_association_or_setup_discards_the_previous_measurement() -> io::Result<()> {
    for joining in [true, false] {
        let mut r = radio();
        let mut s = two_pads(&mut r);
        let t = trial(&mut s)?;
        if joining {
            s.r.peers.get_mut(&2).unwrap().setup = true;
        } else {
            s.clients.0.get_mut(&2).unwrap().last_association = t;
        }
        s.service_playback(t)?;
        s.r.peers.get_mut(&2).unwrap().setup = false;
        assert_eq!(second(&mut s, t, &[Motion::Fast], true)?, 0);
    }
    Ok(())
}

#[test]
fn incompatible_schedules_and_multiple_streams_stay_out() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    let t = setup(&mut s, false)?;
    let generic = s.r.io.policy;
    assert!(s.can_compare_stereo(t));
    s.r.io.policy = mt7922_card().card_policy(FULL_TX);
    assert!(!s.can_compare_stereo(t));
    s.r.io.policy = RadioPolicy::REFERENCE;
    assert!(!s.can_compare_stereo(t));
    s.r.io.policy = generic;
    for mode in [recovery::Mode::Fixed, recovery::Mode::Cold] {
        s.r.wake_timing = mode;
        assert!(!s.can_compare_stereo(t));
    }
    s.r.wake_timing = recovery::Mode::Automatic;
    s.r.split = true;
    assert!(!s.can_compare_stereo(t));
    s.r.split = false;
    s.r.peers.get_mut(&2).unwrap().delivery = ControllerDelivery::DriverUapsd;
    assert!(!s.can_compare_stereo(t));
    s.r.peers.get_mut(&2).unwrap().delivery = ControllerDelivery::HostManaged;
    assert!(s.can_compare_stereo(t));
    let other = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .remove(&1)
        .unwrap();
    s.clients.0.get_mut(&2).unwrap().endpoints.insert(1, other);
    attach_stereo(&mut s, t)?;
    assert!(!s.can_compare_stereo(t));
    Ok(())
}

#[test]
fn trial_keeps_the_second_slot_for_rumble_and_backlog() -> io::Result<()> {
    for motor in [true, false] {
        let mut r = radio();
        let mut s = two_pads(&mut r);
        let t = trial(&mut s)?;
        let p = s.r.peers.get_mut(&1).unwrap();
        let initial = p.audio.get();
        p.queue_at(AP, true, &pcm(1), t)?;
        p.respond(&s.r.io, t, true, false)?;
        let wake = t + INTERVAL;
        p.queue_at(AP, true, &pcm(2), wake)?;
        let other = if motor {
            gip::packet(9, 0, 1, &crate::gamepad::stop_rumble())
        } else {
            pcm(3)
        };
        p.queue_at(AP, true, &other, wake)?;
        p.respond(&s.r.io, wake, true, false)?;
        assert_eq!(s.r.io.frames.take().len(), 2);
        assert_eq!(p.audio.get().submitted, initial.submitted + 2);
        assert_eq!(p.audio.get().with_rumble, u64::from(motor));
    }
    Ok(())
}

#[test]
fn one_late_period_includes_the_wait_before_submission() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    let t = trial(&mut s)?;
    let at = |n| t + Duration::from_millis(n);
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(1), t)?;
    p.respond(&s.r.io, t, true, false)?;
    let first = s.r.io.frames.take().pop().unwrap();
    input(&mut s, 2, at(1))?;
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(2), at(8))?;
    p.respond(&s.r.io, at(8), true, false)?;
    assert!(s.r.io.frames.borrow().is_empty());
    input(&mut s, 2, at(9))?;
    let seq = u16::from_le_bytes([first[22], first[23]]);
    s.r.peers
        .get_mut(&1)
        .unwrap()
        .playback_status(seq, first.len(), true, at(10));
    s.service_playback(at(10))?;
    // This ACK took 14 ms in the driver and 2 ms in Xax. The trial must
    // stop even though the average for a whole second would look fine.
    complete(s.r.peers.get_mut(&1).unwrap(), &s.r.io, at(24));
    s.service_playback(at(24))?;
    assert_eq!(second(&mut s, at(32), &[Motion::Fast], true)?, 0);
    Ok(())
}

#[test]
fn starting_to_play_on_an_idle_pad_needs_a_new_baseline() -> io::Result<()> {
    use Motion::{Delayed, Fast, Idle};
    let mut r = radio();
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND, THIRD]),
    );
    let t = setup(&mut s, true)?;
    assert_eq!(second(&mut s, t, &[Delayed, Idle], true)?, 0);
    let held = second(&mut s, t + Duration::from_secs(1), &[Fast, Fast], true)?;
    assert!((1..=7).contains(&held));
    assert_eq!(
        second(&mut s, t + Duration::from_secs(2), &[Fast, Fast], true)?,
        0
    );
    Ok(())
}
