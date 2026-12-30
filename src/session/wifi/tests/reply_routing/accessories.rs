// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Exercise protected accessory packets on the same link as a real
//! gamepad discovery. Only the AP, Linux input devices and PCM pipes
//! are simulated.
mod playback;
mod rumble;

use super::*;
use crate::session::Route;
use reply_station::Access;
use std::{fs::File, io::Write};

fn deliver(
    s: &mut Session<Wifi<Recording>>,
    pn: &mut u64,
    data: &[u8],
    at: Instant,
) -> io::Result<()> {
    *pn += 1;
    s.wifi_packet(&mut encrypted(FIRST, 9, *pn, data), at)
}

fn attach(
    s: &mut Session<Wifi<Recording>>,
    pn: &mut u64,
    index: u8,
    product: u16,
    descriptor: &[u8],
    now: Instant,
) -> io::Result<()> {
    deliver(s, pn, &hello(index, 0x045e, product, [1, 0, 0, 0]), now)?;
    update(s, now)?;
    assert!(s.clients.0[&1].reply_access() == Access::Busy);
    assert!(!s.r.peers[&1].route.blocked);
    assert!(!s.r.peers[&1].route.confirmed);
    drain(s, 1)?;
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&index)
        .unwrap()
        .record_input = true;
    deliver(
        s,
        pn,
        &gip::packet(4, SYSTEM | index, 2, descriptor),
        now + Duration::from_millis(8),
    )?;
    drain(s, 1)
}

fn chatpad() -> Vec<u8> {
    let report = [
        5, 1, 9, 6, 0xa1, 1, 5, 7, 9, 4, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 1, 0x81, 2, 0xc0,
    ];
    let mut hid = vec![9, 0x21, 0x11, 1, 0, 1, 0x22, report.len() as u8, 0];
    hid.extend(report);
    metadata::class_example("Windows.Xbox.Input.Chatpad", &hid, &[], &[])
}

fn audio_tick(s: &mut Session<Wifi<Recording>>, at: Instant) -> io::Result<()> {
    tick_audio_on(s, 1, at)
}

fn tick_audio_on(s: &mut Session<Wifi<Recording>>, slot: u8, at: Instant) -> io::Result<()> {
    let route = Route {
        id: slot,
        index: 1,
        transmit: &|data, delivery| s.r.peers[&slot].enqueue(AP, true, data, delivery, at),
    };
    let ep = s
        .clients
        .0
        .get_mut(&slot)
        .unwrap()
        .endpoints
        .get_mut(&1)
        .unwrap();
    let action = ep.audio.as_mut().unwrap().tick(at);
    ep.audio_action(&route, action)
}

fn microphone(seq: u8, output: u8) -> Vec<u8> {
    let mut capture = vec![0; 386];
    if output != 0 {
        capture[..2].copy_from_slice(&1536u16.to_le_bytes());
    }
    gip::packet(0x60, SYSTEM | 1, seq, &capture)
}

fn start_headset(
    s: &mut Session<Wifi<Recording>>,
    pn: &mut u64,
    output: u8,
    now: Instant,
) -> io::Result<Option<File>> {
    let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, output], &[]);
    attach(s, pn, 1, 0x02f6, &desc, now)?;
    audio_tick(s, now)?;
    drain(s, 1)?;
    deliver(
        s,
        pn,
        &gip::packet(8, SYSTEM | 1, 3, &[2, 9, output]),
        now + Duration::from_millis(16),
    )?;
    drain(s, 1)?;
    update(s, now + Duration::from_millis(32))?;
    assert!(!s.r.peers[&1].route.blocked);
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&1)
        .unwrap();
    let audio = ep.audio.as_mut().unwrap();
    let (_, mic) = crate::audio::Microphone::open(now)?;
    let (playback, speaker) = (output != 0)
        .then(crate::audio::audio_pipe)
        .transpose()?
        .unzip();
    audio.attach_test_pipes(Some(mic), playback, now);
    deliver(
        s,
        pn,
        &microphone(1, output),
        now + Duration::from_millis(40),
    )?;
    update(s, now + Duration::from_millis(41))?;
    Ok(speaker)
}

#[test]
fn accessory_power_refresh_shares_playback_and_leaves_other_slots_idle() -> io::Result<()> {
    for delivery in [
        ControllerDelivery::HostManaged,
        ControllerDelivery::DriverUapsd,
    ] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let start = two_pads(&mut s, [230; 2])?;
        let mut pn = 3;
        let mut speaker = start_headset(&mut s, &mut pn, 16, start)?.unwrap();
        s.r.peers.get_mut(&1).unwrap().delivery = delivery;
        s.r.io.frames.take();
        let samples = [21; 1536];
        speaker.write_all(&samples)?;
        let at = Instant::now();
        s.tick()?;
        assert!(s.r.peers[&2].pending.borrow().is_empty());
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
        let mut frames = s.r.io.frames.take();
        assert_eq!(frames.len(), 1);
        let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
        let key = ccmp::Key::new(&[9; 16], 1)?;
        let (_, data) = key.open(header, body).unwrap();
        let (render, rest) = gip::Frame::decode(data).unwrap();
        assert_eq!((render.command, render.flags), (0x60, SYSTEM | 1));
        assert_eq!(render.payload, samples);
        assert!(matches!(rest, [5, SYSTEM, _, 1, 3]));
        let stats = s.r.peers[&1].audio.get();
        assert_eq!(
            (stats.submitted, stats.dropped(), stats.with_rumble),
            (1, 0, 0)
        );
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        assert!(
            s.clients.0[&1].endpoints[&0]
                .pad
                .as_ref()
                .unwrap()
                .last_activity()
                .is_none()
        );

        // On idle, STOP only the expansion. Wake it on new desktop data
        // before allowing the next period to use the command path.
        let idle = start + Duration::from_secs(6);
        audio_tick(&mut s, idle)?;
        assert!(s.clients.0[&1].reply_access() == Access::Input);
        drain_at(&mut s, 1, idle)?;
        speaker.write_all(&samples)?;
        let wake = idle + crate::audio::INTERVAL;
        audio_tick(&mut s, wake)?;
        assert!(s.clients.0[&1].reply_access() == Access::Busy);
        drain_at(&mut s, 1, wake)?;
        let mut frames = s.r.io.frames.take();
        assert_eq!(frames.len(), 2);
        for (frame, state) in frames.iter_mut().zip([1, 0]) {
            let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
            let (_, command) = key.open(header, body).unwrap();
            assert!(matches!(command, [5, 0x21, _, 1, value] if *value == state));
        }
        assert!(s.clients.0.values().all(crate::session::Client::connected));
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn chatpad_and_mic_do_not_train_or_confirm_the_primary_clock() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let mut pn = 3;
    let start = feedback(&mut s, 5500);
    let at = |ms| start + Duration::from_millis(ms);
    update(&mut s, start)?;
    assert!(s.r.peers[&1].route.installed);
    attach(&mut s, &mut pn, 2, 0x02f3, &chatpad(), at(8))?;
    update(&mut s, at(40))?;
    assert!(s.r.peers[&1].route.installed);
    let reader = s.clients.0[&1].endpoints[&2]
        .recorded_hid
        .as_ref()
        .unwrap()
        .try_clone()?;
    start_headset(&mut s, &mut pn, 0, at(48))?;
    assert!(s.clients.0[&1].reply_access() == Access::Input);
    assert!(s.r.peers[&1].route.installed);
    let mut buf = [0; 32];
    for n in 2u8..=145 {
        let t = 100 + u64::from(n) * 8;
        let key = gip::packet(0x0b, SYSTEM | 2, n, &[n & 1]);
        deliver(&mut s, &mut pn, &key, at(t))?;
        let count = reader.recv(&mut buf)?;
        assert_eq!(&buf[6..count], &[n & 1]);
        deliver(&mut s, &mut pn, &microphone(n, 0), at(t + 2))?;
        if n == 72 {
            assert_eq!(s.r.peers[&1].recovery.cycle(), None);
            assert!(!s.r.peers[&1].route.confirmed);
            assert_eq!(s.clients.0[&1].rx_stats.report_count(), 1);
        }
        if n > 72 {
            deliver(
                &mut s,
                &mut pn,
                &gip::packet(0x20, 0, n, &[0; 44]),
                at(t + 4),
            )?;
        }
        s.expire_wifi(at(t + 5))?;
        s.update_reply_station(at(t + 5), Duration::ZERO)?;
    }
    assert_eq!(
        s.r.peers[&1].recovery.cycle(),
        Some(Duration::from_millis(8))
    );
    assert!(s.r.peers[&1].route.confirmed);
    assert_eq!(s.clients.0[&1].rx_stats.report_count(), 74);
    s.r.close_reply_station()
}

#[test]
fn stereo_can_try_direct_replies_for_the_other_pad_without_setup_samples() -> io::Result<()> {
    for (mode, active, direct) in [
        (recovery::Mode::Cold, true, false),
        (recovery::Mode::Automatic, false, false),
        (recovery::Mode::Automatic, true, true),
    ] {
        let mut r = radio(mt7922_card().card_policy(FULL_TX));
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let start = two_pads(&mut s, [230, 230])?;
        s.r.wake_timing = mode;
        update(&mut s, start)?;
        assert!(!s.r.peers[&2].route.enabled);
        let mut pn = 3;
        start_headset(&mut s, &mut pn, 16, start)?;
        s.r.io.fast_playback = active;
        let now = start + Duration::from_millis(48);
        update(&mut s, now)?;
        assert!(!s.r.peers[&1].route.enabled);
        assert_eq!(s.r.peers[&2].route.installed, direct);
        assert!(!s.r.peers[&2].route.confirmed);
        s.r.peers.get_mut(&2).unwrap().route.failed = true;
        update(&mut s, now)?;
        assert!(!s.r.peers[&2].route.installed);
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn join_gap_requires_fresh_input_and_stereo_before_one_new_attempt() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let start = two_pads(&mut s, [230, 5500])?;
    s.r.wake_timing = recovery::Mode::Automatic;
    let at = |ms| start + Duration::from_millis(ms);
    update(&mut s, start)?;
    assert!(s.r.peers[&2].route.installed);
    assert!(!s.r.peers[&2].route.confirmed);
    // A different pad taking its time to join must not permanently
    // condemn an otherwise healthy player to the slower reply path.
    s.r.peers.get_mut(&1).unwrap().setup = true;
    update(&mut s, at(260))?;
    assert!(!s.r.peers[&2].route.blocked);
    s.r.peers.get_mut(&1).unwrap().setup = false;
    s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), at(270))?;
    update(&mut s, at(270))?;
    assert!(!s.r.peers[&2].route.enabled);
    start_headset(&mut s, &mut 3, 16, at(280))?;
    s.r.io.fast_playback = true;
    update(&mut s, at(325))?;
    assert!(!s.r.peers[&2].route.enabled);
    s.wifi_packet(
        &mut encrypted(SECOND, 2, 4, &gip::packet(0x20, 0, 2, &[0; 14])),
        at(330),
    )?;
    update(&mut s, at(331))?;
    assert!(s.r.peers[&2].route.installed);
    update(&mut s, at(850))?;
    assert!(s.r.peers[&2].route.failed);
    assert!(!s.r.peers[&2].route.blocked);
    s.r.close_reply_station()
}

#[test]
fn stereo_idle_replies_follow_the_current_poll_and_leave_input_live() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let start = two_pads(&mut s, [230; 2])?;
    s.r.wake_timing = recovery::Mode::Automatic;
    update(&mut s, start)?;
    start_headset(&mut s, &mut 3, 16, start)?;
    s.r.io.fast_playback = true;
    let now = start + Duration::from_millis(100);
    update(&mut s, now)?;
    assert!(s.r.peers[&2].route.installed);
    assert!(s.r.peers[&2].route.shared_stereo);
    s.r.io.frames.take();
    // A flagged wake gets a reply immediately. Idle polls that follow
    // it must neither inherit that flag nor postpone the next reply.
    for (ms, flag, reply) in [
        (0, true, true),
        (8, false, false),
        (16, false, false),
        (24, false, false),
        (32, false, true),
        (40, true, true),
        (48, false, false),
        (113, false, true),
    ] {
        let kind = if flag { 0x31c8 } else { 0x11c8 };
        s.wifi_packet(
            &mut packet(SECOND, kind, &[1, 0]),
            now + Duration::from_millis(ms),
        )?;
        assert_eq!(s.r.io.frames.take().len(), usize::from(reply), "{ms} ms");
    }
    let input = gip::packet(0x20, 0, 2, &[0; 18]);
    s.r.peers.get_mut(&2).unwrap().respond_to(
        &s.r.io,
        now + Duration::from_millis(121),
        true,
        false,
        &input,
    )?;
    assert_eq!(s.r.io.frames.take()[0][0], 0xc8);
    s.r.close_reply_station()?;
    Ok(())
}

#[test]
fn stereo_keeps_the_command_path_until_unplug_and_does_not_block_the_other_player() -> io::Result<()>
{
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let start = two_pads(&mut s, [5500; 2])?;
    let at = |ms| start + Duration::from_millis(ms);
    for _ in 0..2 {
        update(&mut s, start)?;
    }
    let mut pn = 3;
    let mut speaker = start_headset(&mut s, &mut pn, 16, start)?.unwrap();
    assert!(s.clients.0[&1].reply_access() == Access::Playback);
    let changes = s.r.io.async_stations.lock().unwrap().len();
    for n in 0..100u8 {
        let t = 64 + 8 * u64::from(n);
        speaker.write_all(&[n; 1536])?;
        audio_tick(&mut s, at(t))?;
        if n == 5 {
            s.r.gip(
                1,
                FIRST,
                true,
                &gip::packet(9, 0, 2, &crate::gamepad::stop_rumble()),
            )?;
        }
        update(&mut s, at(t))?;
        deliver(
            &mut s,
            &mut pn,
            &gip::packet(0x20, 0, n + 2, &[0; 44]),
            at(t),
        )?;
        s.wifi_packet(
            &mut encrypted(
                SECOND,
                2,
                u64::from(n) + 3,
                &gip::packet(0x20, 0, n + 2, &[0; 14]),
            ),
            at(t + 1),
        )?;
        s.expire_wifi(at(t + 2))?;
        update(&mut s, at(t + 2))?;
        assert!(!s.r.peers[&1].route.blocked);
        assert!(s.r.peers[&2].route.installed);
    }
    assert_eq!(s.r.io.async_stations.lock().unwrap().len(), changes);
    let audio = s.r.peers[&1].audio.get();
    assert_eq!(
        (audio.submitted, audio.dropped(), audio.with_rumble),
        (100, 0, 1)
    );
    assert!(s.r.peers[&2].route.confirmed);
    deliver(
        &mut s,
        &mut pn,
        &gip::packet(3, SYSTEM | 1, 3, &[0]),
        at(864),
    )?;
    update(&mut s, at(865))?;
    assert!(!s.r.peers[&1].route.blocked);
    // A final protected capture frame can follow the inactive status.
    deliver(&mut s, &mut pn, &microphone(2, 16), at(872))?;
    update(&mut s, at(873))?;
    assert!(s.clients.0[&1].reply_access() == Access::Alone);
    update(&mut s, at(1060))?;
    assert!(s.r.peers[&1].route.installed);
    assert!(!s.r.peers[&1].route.confirmed);
    assert!(s.r.peers[&2].route.installed);
    // A genuine replug into the same slot requires discovery again.
    deliver(
        &mut s,
        &mut pn,
        &hello(1, 0x045e, 0x02f6, [1, 0, 0, 0]),
        at(1064),
    )?;
    update(&mut s, at(1065))?;
    assert!(s.clients.0[&1].reply_access() == Access::Busy);
    assert!(!s.r.peers[&1].route.blocked);
    assert!(s.r.peers[&2].route.installed);
    s.r.close_reply_station()
}

#[test]
fn a_bound_chatpad_still_needs_late_completions_and_current_permission() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let mut pn = 3;
    let start = s.r.peers[&1].last_seen;
    attach(&mut s, &mut pn, 2, 0x02f3, &chatpad(), start)?;
    let now = feedback(&mut s, 230);
    update(&mut s, now)?;
    assert!(s.clients.0[&1].reply_access() == Access::Input);
    assert!(!s.r.peers[&1].route.enabled);
    let now = feedback(&mut s, 5500);
    update(&mut s, now)?;
    assert!(s.r.peers[&1].route.installed);
    s.clients.0.get_mut(&1).unwrap().chatpad = Some(false);
    update(&mut s, now)?;
    assert!(!s.r.peers[&1].route.blocked);
    let client = s.clients.0.get_mut(&1).unwrap();
    client.chatpad = Some(true);
    client.endpoints.get_mut(&2).unwrap().hid = None;
    update(&mut s, now)?;
    assert!(!s.r.peers[&1].route.enabled);
    s.r.close_reply_station()
}

#[test]
fn a_held_or_unbound_keyboard_does_not_qualify() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    s.clients.0.get_mut(&1).unwrap().chatpad = Some(false);
    let now = feedback(&mut s, 5500);
    let mut pn = 3;
    attach(&mut s, &mut pn, 2, 0x02f3, &chatpad(), now)?;
    update(&mut s, now + Duration::from_millis(50))?;
    let ep = &s.clients.0[&1].endpoints[&2];
    assert!(ep.held.is_some() && ep.hid.is_none());
    assert!(!s.r.peers[&1].route.enabled);
    Ok(())
}

#[test]
fn shared_xbox_one_input_keeps_one_stereo_send_in_flight_until_completion() -> io::Result<()> {
    let card = mt7922_card().card_policy(FULL_TX);
    let sibling = RadioPolicy {
        xbox_one_recovery: false,
        ..card
    };
    for (policy, shared, mode, motor, hold) in [
        (card, true, recovery::Mode::Automatic, false, true),
        (card, true, recovery::Mode::Automatic, true, true),
        (card, false, recovery::Mode::Automatic, true, false),
        (card, true, recovery::Mode::Cold, true, false),
        (sibling, true, recovery::Mode::Automatic, true, false),
        (
            RadioPolicy::CARD,
            true,
            recovery::Mode::Automatic,
            false,
            false,
        ),
    ] {
        let mut r = radio(policy);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let start = two_pads(&mut s, [230, 5500])?;
        s.r.shared = shared;
        s.r.wake_timing = mode;
        let at = |ms| start + Duration::from_millis(ms);
        update(&mut s, start)?;
        let _speaker = start_headset(&mut s, &mut 3, 16, start)?;
        s.r.io.fast_playback = policy.fixed_stereo[1];
        s.r.io.frames.take();
        let mut outstanding = None;
        for n in 0..6 {
            let t = 64 + n * 8;
            if n == 4 && motor {
                // Preserve the headset limit when a real motor write
                // temporarily displaces the other player's station.
                s.service_playback(at(t - 3))?;
                let pulse = gip::packet(9, 0, 1, &[0, 15, 0, 0, 26, 26, 12, 0, 0]);
                s.r.peers[&2].queue_at(AP, true, &pulse, at(t - 2))?;
                update(&mut s, at(t - 2))?;
                let pad = s.r.peers.get_mut(&2).unwrap();
                assert!(!pad.route.installed);
                pad.respond(&s.r.io, at(t - 1), true, false)?;
                assert_eq!(s.r.io.frames.take()[0][0], 0x88);
            }
            update(&mut s, at(t))?;
            let audio = gip::packet(0x60, SYSTEM | 1, n as u8 + 1, &[0; 1536]);
            let p = s.r.peers.get_mut(&1).unwrap();
            p.queue_at(AP, true, &audio, at(t))?;
            p.respond(&s.r.io, at(t), true, false)?;
            let frames = s.r.io.frames.take();
            if n == 5 {
                assert_eq!(frames.is_empty(), hold);
                break;
            }
            assert_eq!(frames.len(), 1);
            let f = &frames[0];
            let seq = u16::from_le_bytes([f[22], f[23]]);
            if n == 4 {
                outstanding = Some((seq, f.len()));
            } else {
                p.playback_status(seq, f.len(), true, at(t + 4));
            }
        }
        // A real input between the wake and TX status must pass at once.
        let before = s.clients.0[&2].rx_stats.report_count();
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 4, &gip::packet(0x20, 0, 2, &[1; 14])),
            at(105),
        )?;
        assert_eq!(s.clients.0[&2].rx_stats.report_count(), before + 1);
        s.r.io.frames.take();
        let (seq, len) = outstanding.unwrap();
        s.r.peers
            .get_mut(&1)
            .unwrap()
            .playback_status(seq, len, true, at(106));
        s.service_playback(at(106))?;
        assert_eq!(s.r.io.frames.take().len(), usize::from(hold));
        let audio = s.r.peers[&1].audio.get();
        assert_eq!((audio.submitted, audio.dropped()), (6, 0));
        assert!(s.r.io.changes.borrow().is_empty());
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn split_stereo_keeps_the_second_wake_available_during_xbox_one_input() -> io::Result<()> {
    let mut r = radio(RadioPolicy {
        split_stereo: true,
        ..mt7922_card().card_policy(FULL_TX)
    });
    // An admitted second channel has neither a reply worker nor a direct route.
    r.stations.replies = Station::default();
    r.split = true;
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let start = two_pads(&mut s, [230, 5500])?;
    let at = |ms| start + Duration::from_millis(ms);
    s.r.wake_timing = recovery::Mode::Automatic;
    s.r.io.fast_playback = true;
    super::super::stereo::attach_stereo(&mut s, start)?;
    s.r.io.frames.take();
    let play = |s: &mut Session<Wifi<Recording>>, n: u8| -> io::Result<_> {
        let t = at(u64::from(n) * 8);
        s.service_playback(t)?;
        let audio = gip::packet(0x60, SYSTEM | 1, n, &[0; 1536]);
        let p = s.r.peers.get_mut(&1).unwrap();
        p.queue_at(AP, true, &audio, t)?;
        p.respond(&s.r.io, t, true, true)?;
        Ok(s.r.io.frames.take())
    };
    for n in 1..=4 {
        let frames = play(&mut s, n)?;
        assert_eq!(frames.len(), 1);
        let f = &frames[0];
        let seq = u16::from_le_bytes([f[22], f[23]]);
        s.r.peers.get_mut(&1).unwrap().playback_status(
            seq,
            f.len(),
            true,
            at(u64::from(n) * 8 + 4),
        );
    }
    // On 149 + 40 the one-outstanding limit diverted nearly every
    // submission to TX feedback. A real wake must still send period six
    // while period five is waiting for that feedback.
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(SECOND, 2, 3, &input), at(38))?;
    s.clients
        .0
        .get_mut(&2)
        .unwrap()
        .rx_stats
        .set_test_report_time(at(38));
    s.r.io.frames.take();
    assert!(!s.can_recover_replies());
    assert_eq!(s.clients.0[&2].rx_stats.report_count(), 2);
    assert_eq!(play(&mut s, 5)?.len(), 1);
    assert_eq!(play(&mut s, 6)?.len(), 1);
    let audio = s.r.peers[&1].audio.get();
    assert_eq!((audio.submitted, audio.dropped()), (6, 0));
    assert!(s.r.io.stations.borrow().is_empty());
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn brief_reassociation_during_stereo_preserves_only_a_proven_xbox_one_route() -> io::Result<()> {
    let card = mt7922_card().card_policy(FULL_TX);
    for (policy, confirmed, keep) in [
        (card, true, true),
        (card, false, false),
        (RadioPolicy::CARD, true, false),
        (
            intel_card().card_policy(TxCapabilities::default()),
            true,
            false,
        ),
    ] {
        let mut r = radio(policy);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let start = two_pads(&mut s, [230, 5500])?;
        s.r.wake_timing = recovery::Mode::Automatic;
        let at = |ms| start + Duration::from_millis(ms);
        update(&mut s, start)?;
        let _speaker = start_headset(&mut s, &mut 3, 16, start)?;
        s.r.io.fast_playback = policy.fixed_stereo[1];
        update(&mut s, at(48))?;
        let p = s.r.peers.get_mut(&2).unwrap();
        assert!(p.route.installed);
        p.route.confirmed = confirmed;
        let seen = p.last_seen;
        for ms in [80, 86] {
            s.wifi_packet(&mut packet(SECOND, 0x20, &[0; 14]), at(ms))?;
            update(&mut s, at(ms))?;
            assert_eq!(s.r.peers[&2].route.installed, keep);
            assert_eq!(s.r.peers[&2].last_seen, seen);
        }
        let before = s.clients.0[&2].rx_stats.report_count();
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 4, &gip::packet(0x20, 0, 2, &[1; 14])),
            at(100),
        )?;
        assert_eq!(s.clients.0[&2].rx_stats.report_count(), before + 1);
        assert!(s.playback_rate_active() || !policy.fixed_stereo[1]);
        // No number of management requests can extend the silence limit.
        s.wifi_packet(&mut packet(SECOND, 0x20, &[0; 14]), at(599))?;
        update(&mut s, at(600))?;
        assert!(!s.r.peers[&2].route.installed);
        assert!(!s.r.peers[&1].route.blocked);
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn playback_gap_allows_one_recheck_only_after_the_other_players_fresh_input() -> io::Result<()> {
    for rejoin in [false, true] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let start = two_pads(&mut s, [5500; 2])?;
        let at = |n| start + Duration::from_millis(n);
        for _ in 0..2 {
            update(&mut s, start)?;
        }
        let mut pn = 3;
        start_headset(&mut s, &mut pn, 16, start)?;
        let nulls = s.r.io.single_attempt_nulls.get();
        s.r.peers.get_mut(&1).unwrap().next_empty = Some(at(48));
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at(48))?;
        // Playback retains normal host delivery, even on a controller
        // that had previously qualified for direct empty replies.
        assert_eq!(s.r.io.single_attempt_nulls.get(), nulls);
        let p = s.r.peers.get_mut(&2).unwrap();
        p.route.confirmed = true;
        let t = if rejoin {
            p.reassociation(at(80));
            80
        } else {
            // The Series recovered through 261 and 322 ms gaps on the
            // two-controller MT7922. Keep a confirmed entry through those
            // gaps, with a separate bound before the link expires.
            for us in [261_304, 321_990] {
                let now = s.r.peers[&2].last_seen + Duration::from_micros(us);
                update(&mut s, now)?;
                assert!(s.r.peers[&2].route.installed);
                assert!(s.r.peers[&2].route.confirmed);
            }
            520
        };
        update(&mut s, at(t))?;
        assert!(!s.r.peers[&2].route.blocked);
        assert!(!s.r.peers[&2].route.confirmed);
        s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), at(t + 1))?;
        deliver(&mut s, &mut pn, &microphone(2, 16), at(t + 2))?;
        update(&mut s, at(t + 3))?;
        assert!(!s.r.peers[&2].route.enabled);
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 4, &gip::packet(0x20, 0, 2, &[0; 14])),
            at(t + 8),
        )?;
        update(&mut s, at(t + 9))?;
        assert!(!s.r.peers[&2].route.enabled);
        deliver(
            &mut s,
            &mut pn,
            &gip::packet(3, SYSTEM | 1, 3, &[0]),
            at(t + 10),
        )?;
        update(&mut s, at(t + 11))?;
        s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), at(t + 12))?;
        update(&mut s, at(t + 13))?;
        assert!(!s.r.peers[&2].route.enabled);
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 5, &gip::packet(0x20, 0, 3, &[0; 14])),
            at(t + 16),
        )?;
        update(&mut s, at(t + 17))?;
        assert!(s.r.peers[&2].route.installed);
        assert!(!s.r.peers[&2].route.confirmed);
        assert!(s.r.peers[&1].route.installed);
        for seq in 4..=85 {
            let time = at(t + 8 * (u64::from(seq) - 1));
            let data = gip::packet(0x20, 0, seq, &[0; 14]);
            s.wifi_packet(&mut encrypted(SECOND, 2, u64::from(seq) + 2, &data), time)?;
            update(&mut s, time)?;
        }
        let p = s.r.peers.get_mut(&2).unwrap();
        assert!(p.route.confirmed);
        start_headset(&mut s, &mut pn, 16, at(t + 680))?;
        s.r.peers.get_mut(&2).unwrap().reassociation(at(t + 768));
        update(&mut s, at(t + 768))?;
        assert!(s.r.peers[&2].route.failed);
        assert!(!s.r.peers[&2].route.enabled);
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn chat_headset_keeps_format_retries_and_mixer_changes_on_the_host() -> io::Result<()> {
    for timeout in [false, true] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
        series(&mut s)?;
        let mut pn = 3;
        let start = feedback(&mut s, 5500);
        let at = |ms| start + Duration::from_millis(ms);
        update(&mut s, start)?;
        let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, 9], &[]);
        attach(&mut s, &mut pn, 1, 0x0111, &desc, start)?;
        let changes = s.r.io.async_stations.lock().unwrap().len();
        let key = ccmp::Key::new(&[9; 16], 1)?;
        // Drop the first format response or exhaust all four attempts.
        for n in 0..if timeout { 5 } else { 2 } {
            let t = at(32 + n * 1000);
            audio_tick(&mut s, t)?;
            update(&mut s, t)?;
            assert!(!s.r.peers[&1].route.blocked);
            s.r.io.frames.borrow_mut().clear();
            drain(&mut s, 1)?;
            let sent = s.r.io.frames.take();
            assert_eq!(sent.len(), if n == 4 { 1 } else { 2 });
            for (i, mut packet) in sent.into_iter().enumerate() {
                let (header, body) = packet.split_first_chunk_mut::<26>().unwrap();
                let (_, data) = key.open(header, body).unwrap();
                let (frame, rest) = gip::Frame::decode(data).unwrap();
                assert!(rest.is_empty());
                assert_eq!(frame.flags, SYSTEM | 1);
                if i == 0 {
                    assert_eq!((frame.command, frame.payload), (5, &[1][..]));
                } else {
                    assert_eq!((frame.command, frame.payload), (8, &[1, 4][..]));
                }
            }
        }
        if timeout {
            assert!(s.clients.0[&1].endpoints[&1].audio.is_none());
            assert!(s.clients.0[&1].reply_access() == Access::Alone);
        } else {
            deliver(
                &mut s,
                &mut pn,
                &gip::packet(8, SYSTEM | 1, 3, &[1, 4]),
                at(1064),
            )?;
            drain(&mut s, 1)?;
            for (seq, muted, level) in [(4, 0, 80), (5, 1, 70), (6, 0, 80)] {
                let t = at(1100 + u64::from(seq) * 8);
                let controls = gip::packet(8, SYSTEM | 1, seq, &[0, 4 | muted, 0, level, 80]);
                deliver(&mut s, &mut pn, &controls, t)?;
                update(&mut s, t)?;
                let ep = &s.clients.0[&1].endpoints[&1];
                let mixer = ep.audio.as_ref().unwrap().mixer.info().unwrap();
                assert!(mixer.contains(&format!("speaker={level} (read-only)")));
                assert!(mixer.contains(&format!("microphone-mute={muted}")));
                assert!(s.clients.0[&1].reply_access() == Access::Playback);
            }
        }
        assert!(s.clients.0[&1].input_ready());
        assert_eq!(s.r.io.async_stations.lock().unwrap().len(), changes);
        deliver(
            &mut s,
            &mut pn,
            &gip::packet(3, SYSTEM | 1, 7, &[0]),
            at(4200),
        )?;
        update(&mut s, at(4250))?;
        assert!(s.r.peers[&1].route.installed);
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn lost_format_can_retry_alone_on_one_live_empty_window() -> io::Result<()> {
    for (product, formats, request) in [
        (0x0111, [9, 9], &[1, 4][..]),
        (0x02f6, [9, 16], &[2, 9, 16][..]),
        (0x02f6, [9, 0], &[2, 9, 0][..]),
    ] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
        series(&mut s)?;
        let mut pn = 3;
        let start = Instant::now();
        let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &formats, &[]);
        attach(&mut s, &mut pn, 1, product, &desc, start)?;
        let start = Instant::now();
        let at = |n| start + Duration::from_millis(n);
        audio_tick(&mut s, start)?;
        drain(&mut s, 1)?;
        let wake = || packet(FIRST, 0x11c8, &[1, 0]);
        s.r.io.frames.borrow_mut().clear();
        s.wifi_packet(&mut wake(), at(499))?;
        s.wifi_packet(&mut packet(FIRST, 0x19c8, &[1, 0]), at(500))?; // duplicate
        assert!(s.r.io.frames.take().iter().all(|p| p[0] == 0xc8));
        s.r.gip(1, FIRST, true, &gip::packet(5, SYSTEM, 22, &[0]))?;
        s.wifi_packet(&mut wake(), at(501))?;
        s.wifi_packet(&mut wake(), at(509))?;
        s.wifi_packet(&mut wake(), at(517))?;
        let key = ccmp::Key::new(&[9; 16], 1)?;
        let mut bodies = Vec::new();
        for mut sent in s.r.io.frames.take().into_iter().filter(|p| p[0] == 0x88) {
            let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
            bodies.push(key.open(header, body).unwrap().1.to_vec());
        }
        assert_eq!(bodies.len(), 2);
        assert_eq!(bodies[0], gip::packet(5, SYSTEM, 22, &[0]));
        let f = gip::Frame::decode(&bodies[1]).unwrap().0;
        assert_eq!((f.command, f.flags, f.payload), (8, SYSTEM | 1, request));
        deliver(
            &mut s,
            &mut pn,
            &gip::packet(8, SYSTEM | 1, 7, request),
            at(525),
        )?;
        s.wifi_packet(&mut wake(), at(533))?;
        let mut frames = s.r.io.frames.take();
        let (h, b) = frames
            .iter_mut()
            .find(|p| p[0] == 0x88)
            .unwrap()
            .split_first_chunk_mut::<26>()
            .unwrap();
        let f = gip::Frame::decode(key.open(h, b).unwrap().1).unwrap().0;
        assert_eq!((f.command, f.flags, f.payload), (5, SYSTEM | 1, &[0][..]));
        assert!(s.clients.0[&1].input_ready());
    }
    Ok(())
}

#[test]
fn accessory_flood_or_refusal_cannot_retire_a_pad_or_its_sibling() -> io::Result<()> {
    for failure in [None, Some(nix::libc::EINVAL), Some(nix::libc::EMSGSIZE)] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        two_pads(&mut s, [230; 2])?;
        let make = |ep, seq| gip::packet(8, SYSTEM | ep, seq, &[1, 4]);
        if let Some(code) = failure {
            s.r.gip(1, FIRST, true, &make(1, 1))?;
            s.r.io.error.set(Some(code));
            poll(&mut s, FIRST)?;
        } else {
            for seq in 1..=32 {
                s.r.gip(1, FIRST, true, &gip::packet(1, SYSTEM | 1, seq, &[0; 9]))?;
            }
        }
        s.r.gip(1, FIRST, true, &make(2, 2))?;
        let command = gip::packet(5, SYSTEM, 3, &[0]);
        s.r.gip(1, FIRST, true, &command)?;
        assert!(s.r.peers[&1].tx_failure.get().is_none());
        s.expire_wifi(Instant::now())?;
        s.r.io.frames.borrow_mut().clear();
        drain(&mut s, 1)?;
        let mut frames = s.r.io.frames.take();
        let key = ccmp::Key::new(&[9; 16], 1)?;
        assert_eq!(frames.len(), 2);
        for (p, expected) in frames.iter_mut().zip([make(2, 2), command]) {
            let (h, b) = p.split_first_chunk_mut::<26>().unwrap();
            assert_eq!(key.open(h, b).unwrap().1, expected);
        }
        for (slot, mac, key, size) in [(1, FIRST, 9, 44), (2, SECOND, 2, 14)] {
            let before = s.clients.0[&slot].rx_stats.report_count();
            s.wifi_packet(
                &mut encrypted(mac, key, 100, &gip::packet(0x20, 0, 20, &vec![1; size])),
                Instant::now(),
            )?;
            assert_eq!(s.clients.0[&slot].rx_stats.report_count(), before + 1);
        }
    }
    Ok(())
}

#[test]
fn stalled_negotiation_discards_stale_commands_and_accepts_the_same_headset_again() -> io::Result<()>
{
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let mut pn = 3;
    let start = Instant::now();
    let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, 9], &[]);
    attach(&mut s, &mut pn, 1, 0x0111, &desc, start)?;
    let at = |n| start + Duration::from_millis(n);
    // No wake between retry deadlines. Preserve an unrelated command.
    let other = gip::packet(5, SYSTEM | 2, 5, &[0]);
    s.r.gip(1, FIRST, true, &other)?;
    for n in 0..4 {
        audio_tick(&mut s, at(50 + n * 1000))?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
    }
    audio_tick(&mut s, at(4050))?;
    let ep = &s.clients.0[&1].endpoints[&1];
    assert!(ep.detached && ep.audio.is_none() && ep.identity.is_none());
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    s.r.io.frames.take();
    drain_at(&mut s, 1, at(4060))?;
    let key = ccmp::Key::new(&[9; 16], 1)?;
    for (n, mut frame) in s.r.io.frames.take().into_iter().enumerate() {
        let (h, b) = frame.split_first_chunk_mut::<26>().unwrap();
        let (_, data) = key.open(h, b).unwrap();
        if n == 0 {
            assert_eq!(data, other);
        } else {
            assert!(matches!(data, [5, 0x21, _, 1, 1]));
        }
    }
    deliver(
        &mut s,
        &mut pn,
        &gip::packet(8, SYSTEM | gip::ACME | 1, 3, &[1, 4]),
        at(4070),
    )?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert!(s.clients.0[&1].reply_access() == Access::Alone);
    attach(&mut s, &mut pn, 1, 0x0111, &desc, at(4080))?;
    assert!(s.clients.0[&1].endpoints[&1].audio.is_some());
    assert!(s.clients.0[&1].input_ready());
    Ok(())
}

#[test]
fn generic_stereo_only_spaces_idle_polls_after_measured_pressure() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let start = two_pads(&mut s, [230; 2])?;
    update(&mut s, start)?;
    start_headset(&mut s, &mut 3, 16, start)?;
    let now = start + Duration::from_millis(100);
    update(&mut s, now)?;
    assert!(!s.r.peers[&2].route.shared_stereo);
    s.r.io.frames.take();
    for n in 0..12 {
        let at = now + crate::audio::INTERVAL * n;
        let p = s.r.peers.get_mut(&1).unwrap();
        for i in 0..=1 {
            let data = gip::packet(0x60, SYSTEM | 1, (2 * n + i + 1) as u8, &[0; 1536]);
            p.queue_at(AP, true, &data, at)?;
        }
        p.respond(&s.r.io, at, true, false)?;
        let sent = s.r.io.frames.take();
        let f = sent.iter().find(|f| f.len() > 1500).unwrap();
        let mut status = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
        status.extend_from_slice(f);
        s.wifi_packet(&mut status, at + Duration::from_millis(6))?;
    }
    let at = now + Duration::from_millis(96);
    update(&mut s, at)?;
    assert!(s.r.peers[&1].stereo_busy(at));
    assert!(s.r.peers[&2].route.shared_stereo);
    assert!(!s.r.peers[&2].route.installed);
    s.r.io.frames.take();
    // Model a peer already replying to each wake. The ordinary 62 ms
    // timer would otherwise mask the shorter adaptive spacing.
    s.r.peers.get_mut(&2).unwrap().next_empty = None;
    for (ms, flag, expected) in [(0, false, 1), (32, false, 0), (52, false, 1), (60, true, 1)] {
        let kind = if flag { 0x31c8 } else { 0x11c8 };
        s.wifi_packet(
            &mut packet(SECOND, kind, &[1, 0]),
            at + Duration::from_millis(ms),
        )?;
        assert_eq!(s.r.io.frames.take().len(), expected, "{ms}");
    }
    update(&mut s, at + Duration::from_millis(100))?;
    assert!(!s.r.peers[&2].route.shared_stereo);
    s.r.close_reply_station()
}
