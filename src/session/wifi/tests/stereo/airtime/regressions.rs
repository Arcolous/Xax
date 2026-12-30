// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

fn first_send(s: &mut Sim<'_>, t: Instant) -> io::Result<Vec<u8>> {
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(1), t)?;
    p.respond(&s.r.io, t, true, s.r.split)?;
    Ok(s.r.io.frames.take().pop().unwrap())
}

pub(super) fn status(s: &mut Sim<'_>, frame: &[u8], t: Instant, ack: bool) {
    let seq = u16::from_le_bytes([frame[22], frame[23]]);
    s.r.peers
        .get_mut(&1)
        .unwrap()
        .playback_status(seq, frame.len(), ack, t);
}

fn hold(s: &mut Sim<'_>, t: Instant) -> io::Result<Vec<u8>> {
    let first = first_send(s, t)?;
    input(s, 2, t + Duration::from_millis(1))?;
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(2), t + INTERVAL)?;
    p.respond(&s.r.io, t + INTERVAL, true, s.r.split)?;
    assert!(s.r.io.frames.borrow().is_empty());
    Ok(first)
}

#[test]
fn absent_or_negative_status_cannot_strand_a_held_period() -> io::Result<()> {
    for (split, negative) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut r = if split {
            split::shared(RadioPolicy::CARD)
        } else {
            radio()
        };
        let mut s = two_pads(&mut r);
        let t = trial(&mut s)?;
        let at = |n| t + Duration::from_millis(n);
        let initial = s.r.peers[&1].audio.get();
        let first = hold(&mut s, t)?;
        let due = s
            .service_playback(at(8))?
            .expect("bounded release on the original wake");
        assert!(due > at(8) && due <= at(10));
        if negative {
            status(&mut s, &first, at(9), false);
            s.service_playback(at(9))?;
        } else {
            assert_eq!(s.service_playback(at(9))?, Some(due));
            assert!(s.r.io.frames.borrow().is_empty());
            s.service_playback(due)?;
        }
        // No further real wake until 40 ms. The old deadline and a
        // delayed status must never spend the same wake twice.
        let frames = s.r.io.frames.take();
        assert_eq!(frames.len(), 1);
        assert!(frames[0].len() > 1500);
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        assert_eq!(s.service_playback(due)?, None);
        status(&mut s, &frames[0], at(12), true);
        status(&mut s, &first, at(13), true);
        s.service_playback(at(13))?;
        assert!(s.r.io.frames.borrow().is_empty());
        let a = s.r.peers[&1].audio.get();
        assert_eq!(a.submitted - initial.submitted, 2);
        assert_eq!(a.dropped(), initial.dropped());
        input(&mut s, 2, at(17))?;
        input(&mut s, 2, at(33))?;
        assert_eq!(second(&mut s, at(40), &[Motion::Fast], true)?, 0);
    }
    Ok(())
}

#[test]
fn current_poll_and_authenticated_more_data_get_an_immediate_reply() -> io::Result<()> {
    for (split, poll, more) in [
        (false, false, true),
        (false, true, true),
        (false, true, false),
        (true, false, true),
        (true, true, true),
        (true, true, false),
    ] {
        let mut r = if split {
            split::shared(RadioPolicy::CARD)
        } else {
            radio()
        };
        let mut s = two_pads(&mut r);
        let t = trial(&mut s)?;
        let first = first_send(&mut s, t)?;
        let wake = t + INTERVAL;
        let p = s.r.peers.get_mut(&1).unwrap();
        p.more_data = !more;
        p.queue_at(AP, true, &pcm(2), wake)?;
        if poll {
            let kind = if more { 0x31c8 } else { 0x11c8 };
            s.wifi_packet(&mut packet(FIRST, kind, &[1, 0]), wake)?;
        } else {
            let before = s.clients.0[&1].rx_stats.report_count();
            let data = gip::packet(0x20, 0, 2, &[1; 14]);
            let mut frame = packet(FIRST, 0x6188, &[]);
            let hdr = frame[8..].try_into().unwrap();
            ccmp::Key::new(&[1; 16], 3)?.seal(&hdr, &data, &mut frame)?;
            s.wifi_packet(&mut frame, wake)?;
            assert_eq!(s.clients.0[&1].rx_stats.report_count(), before + 1);
            s.clients
                .0
                .get_mut(&1)
                .unwrap()
                .rx_stats
                .set_test_report_time(wake);
        }
        s.service_playback(wake)?;
        assert_eq!(
            s.r.io.frames.take().len(),
            usize::from(more),
            "poll={poll} more={more}"
        );
        let ack = wake + Duration::from_millis(1);
        status(&mut s, &first, ack, true);
        s.service_playback(ack)?;
        assert_eq!(s.r.io.frames.take().len(), usize::from(!more));
    }
    Ok(())
}

#[test]
fn slower_players_are_protected_even_below_the_entry_threshold() -> io::Result<()> {
    use Motion::{Delayed, Fast, Idle, Slow25, Stalled5};
    for motion in [Stalled5, Idle] {
        let mut r = radio();
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND, THIRD]),
        );
        let t = setup(&mut s, true)?;
        let mut run =
            |n, inputs: [Motion; 2]| second(&mut s, t + Duration::from_secs(n), &inputs, true);
        assert_eq!(run(0, [Delayed, Slow25])?, 0);
        assert_eq!(run(1, [Fast, Slow25])?, 25);
        assert!((1..=2).contains(&run(2, [Fast, motion])?));
        assert_eq!(run(3, [Fast, Slow25])?, 0);
    }
    Ok(())
}

#[test]
fn late_playback_checks_do_not_turn_regular_input_into_congestion() -> io::Result<()> {
    for jitter in [false, true] {
        let mut r = radio();
        let mut s = two_pads(&mut r);
        let start = setup(&mut s, false)?;
        let initial = s.r.peers[&1].audio.get();
        let mut frames = std::collections::VecDeque::new();
        for n in 0..1000 {
            let t = start + Duration::from_millis(n);
            let ms = n % 40;
            if [0, 8, 20, 24, 32].contains(&ms) {
                frames.push_back(first_send(&mut s, t)?);
            } else if [9, 12, 22, 28, 36].contains(&ms) {
                status(&mut s, &frames.pop_front().unwrap(), t, true);
            } else if n % 12 != 0 {
                continue;
            }
            // All primary reports arrive 12 ms apart. Only the work
            // after delivery varies, creating apparent 8/16 ms gaps.
            if n % 12 == 0 {
                deliver(&mut s, 2, t)?;
            }
            let delayed = jitter && matches!(n % 120, 12 | 36 | 84 | 108);
            s.service_playback(if delayed {
                t + Duration::from_millis(4)
            } else {
                t
            })?;
        }
        assert!(frames.is_empty());
        assert_eq!(
            s.r.peers[&1].audio.get().stereo_acked - initial.stereo_acked,
            125
        );
        let t = start + Duration::from_secs(1);
        s.service_playback(t)?;
        assert_eq!(second(&mut s, t, &[Motion::Fast], true)?, 0);
    }
    Ok(())
}

#[test]
fn new_wake_supersedes_the_timer_even_before_the_first_ack() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    let t = trial(&mut s)?;
    let first = hold(&mut s, t)?;
    let due = s.service_playback(t + INTERVAL)?.unwrap();
    let next = t + Duration::from_millis(9);
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), next)?;
    let packets = s.r.io.frames.take();
    assert_eq!(packets.len(), 1);
    assert!(packets[0].len() > 1500);
    status(&mut s, &first, next, true);
    assert_eq!(s.service_playback(due)?, None);
    assert!(s.r.io.frames.borrow().is_empty());
    Ok(())
}

#[test]
fn hold_cannot_pass_a_control_join_or_rejected_write() -> io::Result<()> {
    enum Event {
        Rumble,
        Joining,
        Refused,
    }
    for event in [Event::Rumble, Event::Joining, Event::Refused] {
        let mut r = radio();
        let mut s = two_pads(&mut r);
        let t = trial(&mut s)?;
        hold(&mut s, t)?;
        let due = s.service_playback(t + INTERVAL)?.unwrap();
        match event {
            Event::Rumble => s.r.peers[&1].queue_at(
                AP,
                true,
                &gip::packet(9, 0, 1, &crate::gamepad::stop_rumble()),
                due,
            )?,
            Event::Joining => s.r.peers.get_mut(&2).unwrap().setup = true,
            Event::Refused => s.r.io.error.set(Some(nix::libc::ENOBUFS)),
        }
        assert_eq!(s.service_playback(due)?, None);
        assert!(s.r.io.error.get().is_none());
        assert_eq!(s.service_playback(due + Duration::from_millis(1))?, None);
        assert!(s.r.io.frames.borrow().is_empty());
        s.r.peers.get_mut(&2).unwrap().setup = false;
        let p = s.r.peers.get_mut(&1).unwrap();
        p.respond(&s.r.io, t + INTERVAL * 2, true, false)?;
        assert_eq!(s.r.io.frames.take().len(), 1);
        assert!(p.pending.borrow().is_empty());
        assert_eq!(
            p.audio.get().with_rumble,
            u64::from(matches!(event, Event::Rumble))
        );
    }
    Ok(())
}

#[test]
fn unobserved_report_gaps_disqualify_only_the_incomplete_window() -> io::Result<()> {
    let mut r = radio();
    let mut s = two_pads(&mut r);
    let t = setup(&mut s, false)?;
    deliver(&mut s, 2, t)?;
    deliver(&mut s, 2, t)?;
    s.service_playback(t)?;
    assert_eq!(second(&mut s, t, &[Motion::Delayed], true)?, 0);
    assert_eq!(
        second(&mut s, t + Duration::from_secs(1), &[Motion::Delayed], true)?,
        0
    );
    assert_eq!(
        second(&mut s, t + Duration::from_secs(2), &[Motion::Fast], true)?,
        25
    );
    Ok(())
}
