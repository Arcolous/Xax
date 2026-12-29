// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Xbox One and Series discovery and input sessions on a simulated AP. The
//! worker uses the same single outstanding request as the live socket.
use super::*;
use reply_station::Station;

mod accessories;

fn radio(policy: RadioPolicy) -> Wifi<Recording> {
    let mut r = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy,
            ..Recording::default()
        },
    );
    r.stations.replies = Station::new(policy, FULL_TX);
    r.wake_timing = recovery::Mode::Cold;
    r.profiles = Some(profiles::Profiles::new(
        Mode::Independent,
        true,
        false,
        vec![],
    ));
    r
}

fn series(s: &mut Session<Wifi<Recording>>) -> io::Result<()> {
    let id = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
    begin_discovery_for(s, 1, FIRST, 9, 2, &id, &identify)?;
    finish_series(s, Instant::now())
}

fn finish_series(s: &mut Session<Wifi<Recording>>, now: Instant) -> io::Result<()> {
    drain_at(s, 1, now)?;
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &capabilities_reply()), now)?;
    drain_at(s, 1, now)?;
    let active = gip::packet(3, SYSTEM, 2, &[0x80, 0, 0, 0]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &active), now)?;
    let input = gip::packet(0x20, 0, 1, &[0; 44]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 3, &input), now)?;
    drain_at(s, 1, now)?;
    s.expire_wifi(now)?;
    assert!(s.clients.0[&1].input_ready());
    assert!(!s.r.peers[&1].series_default);
    Ok(())
}

fn feedback(s: &mut Session<Wifi<Recording>>, delay: u64) -> Instant {
    let p = s.r.peers.get_mut(&1).unwrap();
    for seq in 1..=12 {
        p.last_seen += Duration::from_millis(8);
        p.recovery.wake(Duration::from_millis(8));
        p.recovery.sent(seq, p.last_seen);
        if delay != 0 {
            p.recovery
                .status(seq, true, p.last_seen + Duration::from_micros(delay));
        }
    }
    p.last_seen
}

fn update(s: &mut Session<Wifi<Recording>>, at: Instant) -> io::Result<()> {
    s.update_reply_station(at, Duration::from_millis(30))?;
    s.r.stations.replies.settle()?;
    s.update_reply_station(at, Duration::from_millis(30))?;
    Ok(())
}

#[test]
fn needs_both_capabilities_and_an_unreserved_host_queue() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, mt7922_card().card_policy(FULL_TX)] {
        assert!(Station::new(policy, FULL_TX).supported);
        for tx in [
            TxCapabilities {
                new_station: false,
                ..FULL_TX
            },
            TxCapabilities {
                ap_uapsd: false,
                ..FULL_TX
            },
        ] {
            assert!(!Station::new(policy, tx).supported);
        }
    }
    for policy in [
        receiver("02e6").receiver_policy(1, 1)?,
        receiver("02fe").receiver_policy(1, 1)?,
        intel_card().card_policy(FULL_TX),
        intel_43f0().card_policy(FULL_TX),
    ] {
        assert!(!Station::new(policy, FULL_TX).supported);
    }
    Ok(())
}

#[test]
fn measured_late_series_qualifies_without_a_card_id_or_preset() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, mt7922_card().card_policy(FULL_TX)] {
        for delay in [0, 230, 5500] {
            let mut r = radio(policy);
            let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
            series(&mut s)?;
            let at = feedback(&mut s, delay);
            update(&mut s, at)?;
            assert_eq!(s.r.peers[&1].route.installed, delay == 5500);
            s.r.close_reply_station()?;
            assert_eq!(
                s.r.io.async_stations.lock().unwrap().len(),
                if delay == 5500 { 2 } else { 0 }
            );
        }
    }
    Ok(())
}

#[test]
fn background_removal_preserves_input_and_releases_exactly_one_command_on_a_real_poll()
-> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let start = feedback(&mut s, 5500);
    let at = |n| start + Duration::from_millis(n);
    update(&mut s, start)?;
    s.r.io.frames.borrow_mut().clear();
    let wake = || packet(FIRST, 0x11c8, &[1, 0]);
    s.wifi_packet(&mut wake(), at(8))?;
    assert_eq!(s.r.io.frames.borrow()[0][0], 0xc8);
    assert_eq!(s.r.io.rates.borrow().last(), Some(&true));
    s.r.io.frames.borrow_mut().clear();
    let msg = gip::packet(5, SYSTEM, 10, &[1]);
    s.r.gip(1, FIRST, true, &msg)?;
    let count = s.clients.0[&1].rx_stats.report_count();
    let seq = s.r.peers[&1].sequence.get();
    // The worker may have finished, but its deletion result has not
    // been consumed. No command can leak to the driver in this window.
    assert_eq!(
        s.update_reply_station(at(9), Duration::from_secs(1))?,
        Duration::from_millis(1)
    );
    let input = gip::packet(0x20, 0, 2, &[0; 44]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 4, &input), at(16))?;
    assert_eq!(s.clients.0[&1].rx_stats.report_count(), count + 1);
    assert_eq!(s.r.peers[&1].sequence.get(), seq.wrapping_add(16));
    let replies = s.r.io.frames.take();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0][0], 0xc8);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.r.stations.replies.settle()?;
    update(&mut s, at(17))?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut wake(), at(24))?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    let mut frames = s.r.io.frames.take();
    assert_eq!(frames.len(), 1);
    assert_eq!(s.r.io.rates.borrow().last(), Some(&false));
    let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
    assert_eq!(
        ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap().1,
        msg
    );
    update(&mut s, at(29))?;
    assert!(!s.r.peers[&1].route.blocked);
    update(&mut s, at(52))?;
    assert!(s.r.peers[&1].route.installed);
    s.r.remove(1)?;
    assert_eq!(
        *s.r.io.async_stations.lock().unwrap(),
        vec![(FIRST, 1), (FIRST, 0), (FIRST, 1), (FIRST, 0)]
    );
    Ok(())
}

#[test]
fn no_trial_for_non_gamepads_unknown_accessories_guided_pairing_split_or_conflicting_entries()
-> io::Result<()> {
    for kind in 0..=8 {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        if kind == 0 {
            connect(&mut s, 1, FIRST, 1)?;
            s.expire_wifi(Instant::now())?;
        } else {
            series(&mut s)?;
        }
        match kind {
            0 => {
                s.clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap()
                    .gamepad_layout = false
            }
            1 => s.r.diagnostic = true,
            2 => s.r.calibrate = true,
            3 => s.pair.opened_at = Some(Instant::now()),
            4 => s.r.split = true,
            5 => {
                s.r.stations.owned.insert(FIRST, 1);
            }
            6 => s.r.wake_timing = recovery::Mode::Fixed,
            7 => {
                s.clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .insert(1, Default::default());
            }
            8 => s.r.peers[&1].noack_refused.set(true),
            _ => unreachable!(),
        }
        let at = feedback(&mut s, 5500);
        update(&mut s, at)?;
        assert!(!s.r.peers[&1].route.enabled);
        assert!(s.r.io.async_stations.lock().unwrap().is_empty());
    }
    Ok(())
}

#[test]
fn refused_station_does_not_claim_foreign_entries_or_retry_uncertain_requests() -> io::Result<()> {
    for errno in [
        nix::libc::EEXIST,
        nix::libc::EOPNOTSUPP,
        nix::libc::ENOBUFS,
        nix::libc::ETIMEDOUT,
    ] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
        series(&mut s)?;
        let now = feedback(&mut s, 5500);
        s.r.io.station_error.set(Some(errno));
        let ambiguous = matches!(errno, nix::libc::ENOBUFS | nix::libc::ETIMEDOUT);
        assert_eq!(update(&mut s, now).is_err(), ambiguous);
        if !ambiguous {
            update(&mut s, now)?;
            assert!(!s.r.peers[&1].route.enabled);
            s.expire_wifi(now)?;
            assert!(s.r.peers[&1].learning);
        }
        assert_eq!(s.r.close_reply_station().is_err(), ambiguous);
        assert_eq!(*s.r.io.async_stations.lock().unwrap(), vec![(FIRST, 1)]);
    }
    Ok(())
}

#[test]
fn ineffective_or_silent_station_restores_host_timing_for_the_link() -> io::Result<()> {
    for scenario in 0..3 {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
        series(&mut s)?;
        let mut now = feedback(&mut s, 5500);
        update(&mut s, now)?;
        assert!(s.r.peers[&1].route.installed);
        let p = s.r.peers.get_mut(&1).unwrap();
        match scenario {
            0 => now += Duration::from_millis(255),
            1 => {
                now += Duration::from_millis(100);
                p.reassociation(now);
            }
            _ => {
                p.more_data = true;
                for seq in 1..=3 {
                    let last = p.last_seen;
                    now += Duration::from_millis(65);
                    p.last_seen = now;
                    p.observe_input(1, now, last, seq);
                }
            }
        }
        update(&mut s, now)?;
        s.expire_wifi(now)?;
        assert!(!s.r.peers[&1].route.blocked);
        assert!(s.r.peers[&1].learning);
        let more = feedback(&mut s, 5500);
        update(&mut s, more)?;
        assert!(!s.r.peers[&1].route.enabled);
        assert_eq!(
            *s.r.io.async_stations.lock().unwrap(),
            vec![(FIRST, 1), (FIRST, 0)]
        );
    }
    Ok(())
}

#[test]
fn confirmation_requires_fresh_input_and_is_never_saved_as_an_offset() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let mut now = feedback(&mut s, 5500);
    update(&mut s, now)?;
    let guard = interface::Guard::new(None);
    for _ in 0..75 {
        now += Duration::from_millis(8);
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
    }
    s.confirm_timings(&guard);
    assert!(s.r.timing_profile().is_none());
    for seq in 2..=70 {
        now += Duration::from_millis(8);
        let input = gip::packet(0x20, 0, seq, &[0; 44]);
        s.wifi_packet(&mut encrypted(FIRST, 9, seq as u64 + 2, &input), now)?;
    }
    s.confirm_timings(&guard);
    let live = s.r.timing_profile().unwrap();
    assert_eq!(live.direct_report_us, Some(8000));
    assert_eq!(live.replies, status::Timings::default());
    assert!(guard.timings.lock().unwrap().is_none());
    s.r.split = true;
    update(&mut s, now)?;
    assert!(s.r.timing_profile().is_none());
    assert!(!s.r.peers[&1].route.blocked);
    Ok(())
}

#[test]
fn elite_main_and_split_paddles_confirm_one_direct_reply_per_wake() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    let (pid, major, minor, len, descriptor) = v2_gamepads()[4].clone();
    let id = hello(0, 0x045e, pid, [major, minor, 0, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &descriptor);
    begin_discovery_for(&mut s, 1, FIRST, 9, 2, &id, &identify)?;
    drain(&mut s, 1)?;
    let main = |seq| gip::packet(0x20, 0, seq, &vec![0; usize::from(len)]);
    for (pn, msg) in [
        (1, capabilities_reply()),
        (2, gip::packet(3, SYSTEM, 2, &[0x80, 0, 0, 0])),
        (3, main(1)),
        (
            4,
            gip::packet(1, SYSTEM, 1, &[0, 0x4d, 0, 2, 0, 0, 0, 0, 0]),
        ),
    ] {
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &msg), Instant::now())?;
        drain(&mut s, 1)?;
    }
    s.expire_wifi(Instant::now())?;
    let mut now = feedback(&mut s, 5500);
    update(&mut s, now)?;
    assert!(s.r.peers[&1].route.installed);
    for suffix in [
        gip::packet(0x0c, 0, 2, &[0; 16]),
        gip::packet(0x0c, 1, 2, &[0; 17]),
        main(3),
    ] {
        let mut data = main(2);
        data.extend(suffix);
        assert_eq!(peer::sample_sequence(&data, &s.clients.0[&1]), None);
    }
    for seq in 2..=66 {
        now += Duration::from_millis(8);
        let mut data = main(seq);
        let mut paddles = [0; 17];
        paddles[14] = seq % 16;
        data.extend(gip::packet(0x0c, 0, seq, &paddles));
        s.wifi_packet(&mut encrypted(FIRST, 9, u64::from(seq) + 3, &data), now)?;
        s.update_reply_station(now, Duration::ZERO)?;
        assert_eq!(s.r.peers[&1].route.confirmed, seq == 66);
    }
    assert_eq!(s.clients.0[&1].rx_stats.report_count(), 66);
    s.r.close_reply_station()
}

#[test]
fn repeated_idle_ack_does_not_hold_the_station_off_like_a_rumble_stream() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let start = feedback(&mut s, 5500);
    let at = |n| start + Duration::from_millis(n);
    update(&mut s, start)?;
    let keepalive = |seq| {
        [
            1,
            SYSTEM,
            seq,
            9,
            0,
            gip::KEEPALIVE,
            SYSTEM,
            1,
            0,
            0,
            0,
            0,
            0,
        ]
    };
    let wake = || packet(FIRST, 0x11c8, &[1, 0]);
    for when in [0, 65] {
        for _ in 0..2 {
            s.r.gip(1, FIRST, true, &keepalive(71))?;
        }
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        update(&mut s, at(when))?;
        s.wifi_packet(&mut wake(), at(when + 8))?;
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        update(&mut s, at(when + 25))?;
        assert!(s.r.peers[&1].route.installed);
    }
    let p = s.r.peers.get_mut(&1).unwrap();
    p.route.submitted(at(100), p.recovery.cycle(), true);
    p.route.submitted(at(120), p.recovery.cycle(), true);
    p.route.submitted(at(125), p.recovery.cycle(), false);
    update(&mut s, at(200))?;
    assert!(!s.r.peers[&1].route.blocked);
    s.r.close_reply_station()
}

#[test]
fn sleep_waits_for_pending_add_before_sending_shutdown() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let now = feedback(&mut s, 5500);
    s.update_reply_station(now, Duration::from_millis(10))?;
    assert!(s.r.peers[&1].route.blocked);
    s.prepare_sleep()?;
    assert_eq!(
        *s.r.io.async_stations.lock().unwrap(),
        vec![(FIRST, 1), (FIRST, 0)]
    );
    assert!(s.r.stopping);
    assert!(!s.r.peers[&1].route.blocked);
    assert!(s.r.peers[&1].shutdown_pending());
    Ok(())
}

#[test]
fn cold_setup_uses_late_measurements_without_routing_discovery_commands_through_the_ap()
-> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let id = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
    for body in [id, identify] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &body), Instant::now())?;
        drain(&mut s, 1)?;
    }
    let now = feedback(&mut s, 5500);
    let at = |n| now + Duration::from_millis(n);
    s.expire_wifi(now)?;
    assert!(s.r.peers[&1].setup_recovery);
    assert!(s.r.setup_retry[&FIRST].late);
    update(&mut s, now)?;
    assert!(!s.r.peers[&1].route.blocked);
    let client = s.clients.0.get_mut(&1).unwrap();
    let primary = client.endpoints.get_mut(&0).unwrap();
    primary.record_input = true;
    primary.auth_version = Some(2);
    client.link = Link::key_installed(3, now);
    s.r.install_key(1, &[9; 16], 1)?;
    s.r.gip(1, FIRST, false, &[6, SYSTEM, 1, 2, 1, 0])?;
    update(&mut s, now)?;
    assert!(!s.r.peers[&1].route.blocked);
    let wake = || packet(FIRST, 0x11c8, &[1, 0]);
    s.wifi_packet(&mut wake(), at(8))?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0x88);
    update(&mut s, at(9))?;
    assert!(!s.r.peers[&1].route.blocked);
    update(&mut s, at(28))?;
    assert!(s.r.peers[&1].route.installed);
    s.wifi_packet(&mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM), at(32))?;
    assert!(s.clients.0[&1].awaiting_discovery());
    update(&mut s, at(33))?;
    assert!(!s.r.peers[&1].route.blocked);
    assert_eq!(
        *s.r.io.async_stations.lock().unwrap(),
        vec![(FIRST, 1), (FIRST, 0)]
    );
    s.wifi_packet(&mut wake(), at(40))?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(&frames.last().unwrap()[..2], &[0x88, 0x42]);
    Ok(())
}

#[test]
fn pairing_hint_waits_for_a_spare_station_slot() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    r.pairing_support = [pairing::Support::Station; 2];
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    series(&mut s)?;
    let at = feedback(&mut s, 5500);
    update(&mut s, at)?;
    assert!(s.r.peers[&1].route.installed);
    s.start_pairing(at)?;
    s.update_reply_station(at, Duration::from_millis(10))?;
    assert!(s.r.peers[&1].route.blocked);
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1, 1]), at)?;
    s.wifi_packet(&mut pairing_status(SECOND, 0, false), at)?;
    s.wifi_packet(&mut pairing_status(SECOND, 1, false), at)?;
    assert!(s.r.io.stations.borrow().is_empty());
    assert!(s.r.stations.hint.is_none());
    update(&mut s, at)?;
    assert!(!s.r.peers[&1].route.blocked);
    s.prepare_pairing_retry(SECOND, at)?;
    assert_eq!(s.r.stations.hint, Some(SECOND));
    Ok(())
}

// Both controllers use the same sequence numbers. Only the destination
// address distinguishes TX status, even when slot two completes first.
fn two_pads(s: &mut Session<Wifi<Recording>>, delays: [u64; 2]) -> io::Result<Instant> {
    s.r.shared = true;
    series(s)?;
    connect(s, 2, SECOND, 2)?;
    s.expire_wifi(Instant::now())?;
    let mut now = Instant::now();
    for seq in 1u16..=12 {
        now += Duration::from_millis(8);
        for p in s.r.peers.values_mut() {
            p.last_seen = now;
            p.recovery.wake(Duration::from_millis(8));
            p.recovery.sent(seq << 4, now);
        }
        for (mac, delay) in [(SECOND, delays[1]), (FIRST, delays[0])] {
            let mut tx = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
            let mut frame = wire::frame(0x02c8, AP, mac, &[0, 0]);
            frame[22..24].copy_from_slice(&(seq << 4).to_le_bytes());
            tx.extend(frame);
            s.wifi_packet(&mut tx, now + Duration::from_micros(delay))?;
        }
    }
    Ok(now + Duration::from_millis(6))
}

#[test]
fn only_the_late_controller_qualifies_regardless_of_product_or_slot() -> io::Result<()> {
    for delays in [[230, 5500], [5500, 230], [230, 230]] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let at = two_pads(&mut s, delays)?;
        update(&mut s, at)?;
        for (&id, p) in &s.r.peers {
            assert_eq!(p.route.installed, delays[usize::from(id - 1)] == 5500);
            assert!(!p.learning && !p.series_default);
        }
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn both_routes_confirm_and_each_command_waits_only_for_its_own_entry() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let mut now = two_pads(&mut s, [5500, 5300])?;
    update(&mut s, now)?;
    assert_eq!(s.r.stations.next_aid()?, 3);
    update(&mut s, now)?;
    assert!(s.r.peers.values().all(|p| p.route.installed));
    let guard = interface::Guard::new(None);
    for seq in 2..=70 {
        now += Duration::from_millis(8);
        for (mac, key, len) in [(FIRST, 9, 44), (SECOND, 2, 14)] {
            let input = gip::packet(0x20, 0, seq, &vec![0; len]);
            s.wifi_packet(&mut encrypted(mac, key, u64::from(seq) + 2, &input), now)?;
        }
        s.expire_wifi(now)?;
        s.update_reply_station(now, Duration::ZERO)?;
    }
    s.confirm_timings(&guard);
    let live = s.r.live_controllers();
    assert_eq!(live.len(), 2);
    assert_eq!(live[&1].context.product, 0x0b12);
    assert_eq!(live[&2].context.product, 0x02d1);
    assert!(live.values().all(|p| p.direct_report_us == Some(8000)));
    assert!(s.r.timing_profile().is_none());
    assert!(guard.timings.lock().unwrap().is_none());

    s.r.io.frames.borrow_mut().clear();
    for (id, mac) in [(1, FIRST), (2, SECOND)] {
        s.r.gip(id, mac, true, &gip::packet(5, SYSTEM, 10, &[1]))?;
    }
    s.update_reply_station(now, Duration::ZERO)?;
    s.r.stations.replies.settle()?;
    s.update_reply_station(now, Duration::ZERO)?;
    let waiting = s.r.peers.values().filter(|p| p.route.blocked).count();
    assert_eq!(waiting, 1);
    for mac in [FIRST, SECOND] {
        s.wifi_packet(
            &mut packet(mac, 0x11c8, &[1, 0]),
            now + Duration::from_millis(8),
        )?;
    }
    let frames = s.r.io.frames.take();
    assert_eq!(frames.iter().filter(|f| f[0] == 0x88).count(), 1);
    assert_eq!(frames.iter().filter(|f| f[0] == 0xc8).count(), 1);
    update(&mut s, now + Duration::from_millis(9))?;
    for mac in [FIRST, SECOND] {
        s.wifi_packet(
            &mut packet(mac, 0x11c8, &[1, 0]),
            now + Duration::from_millis(16),
        )?;
    }
    assert_eq!(
        s.r.io
            .frames
            .borrow()
            .iter()
            .filter(|f| f[0] == 0x88)
            .count(),
        1
    );
    assert!(s.r.peers.values().all(|p| p.pending.borrow().is_empty()));
    for _ in 0..2 {
        update(&mut s, now + Duration::from_millis(40))?;
    }
    assert!(s.r.peers.values().all(|p| p.route.installed));
    s.prepare_sleep()?;
    assert!(s.r.stations.replies.idle());
    assert_eq!(s.r.io.async_stations.lock().unwrap().len(), 8);
    Ok(())
}

#[test]
fn a_full_station_table_or_a_rejoin_does_not_disable_the_other_player() -> io::Result<()> {
    for refuse in [false, true] {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let now = two_pads(&mut s, [5500; 2])?;
        if refuse {
            s.r.io.station_error.set(Some(nix::libc::ENOSPC));
        }
        for _ in 0..2 {
            update(&mut s, now)?;
        }
        if !refuse {
            s.r.peers
                .get_mut(&1)
                .unwrap()
                .reassociation(now + Duration::from_millis(60));
            update(&mut s, now + Duration::from_millis(61))?;
        }
        assert!(s.r.peers[&1].route.failed);
        assert!(!s.r.peers[&1].route.blocked);
        assert!(s.r.peers[&2].route.installed);
        s.r.remove(1)?;
        assert!(s.r.peers[&2].route.installed);
        s.r.close_reply_station()?;
        let log = s.r.io.async_stations.lock().unwrap();
        assert_eq!(
            log.iter()
                .filter(|&&(mac, aid)| mac == FIRST && aid == 0)
                .count(),
            usize::from(!refuse)
        );
        assert_eq!(
            log.iter()
                .filter(|&&(mac, aid)| mac == SECOND && aid == 0)
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn a_reused_slot_cannot_send_through_a_retiring_entry() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let now = two_pads(&mut s, [5500; 2])?;
    for _ in 0..2 {
        update(&mut s, now)?;
    }
    s.r.remove(1)?;
    assert!(s.r.associate(1, FIRST)?);
    assert!(s.r.peers[&1].route.blocked);
    s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 1, &[]))?;
    let queued = s.r.peers[&1].pending.borrow().len();
    assert!(queued > 0);
    s.r.io.frames.borrow_mut().clear();
    s.r.peers
        .get_mut(&1)
        .unwrap()
        .respond(&s.r.io, now, true, false)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), queued);
    assert!(s.r.io.frames.borrow().is_empty());
    update(&mut s, now)?;
    assert!(!s.r.peers[&1].route.blocked);
    assert!(s.r.peers[&2].route.installed);
    s.r.close_reply_station()?;
    Ok(())
}

#[test]
fn confirmed_ack_spares_the_other_uplink_without_delaying_data_or_a_slow_wake() -> io::Result<()> {
    for scenario in 0..5 {
        let mut r = radio(RadioPolicy::CARD);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let now = two_pads(&mut s, [5500; 2])?;
        let at = |n| now + Duration::from_millis(n);
        for _ in 0..2 {
            update(&mut s, now)?;
        }
        s.r.peers.get_mut(&1).unwrap().route.confirmed = scenario != 4;
        let ack = [
            1,
            SYSTEM,
            71,
            9,
            0,
            gip::KEEPALIVE,
            SYSTEM,
            1,
            0,
            0,
            0,
            0,
            0,
        ];
        s.r.gip(1, FIRST, true, &ack)?;
        update(&mut s, now)?;
        let poll = |mac| packet(mac, 0x11c8, &[1, 0]);
        s.r.io.frames.borrow_mut().clear();
        s.wifi_packet(&mut poll(FIRST), at(8))?;
        assert_eq!(s.r.io.frames.take()[0][0], 0x88);
        if scenario == 1 {
            s.r.gip(1, FIRST, true, &gip::packet(5, SYSTEM, 11, &[1]))?;
        }
        if scenario == 2 {
            s.r.peers.get_mut(&1).unwrap().more_data = true;
        }
        s.wifi_packet(&mut poll(FIRST), at(if scenario == 3 { 73 } else { 16 }))?;
        let frames = s.r.io.frames.take();
        if scenario == 0 {
            assert!(frames.is_empty());
            s.wifi_packet(&mut poll(SECOND), at(17))?;
            assert_eq!(s.r.io.frames.take()[0][0], 0xc8);
            s.wifi_packet(&mut poll(FIRST), at(24))?;
            assert!(s.r.io.frames.borrow().is_empty());
            s.wifi_packet(&mut poll(FIRST), at(32))?;
            assert_eq!(s.r.io.frames.take()[0][0], 0xc8);
        } else {
            assert_eq!(frames[0][0], if scenario == 1 { 0x88 } else { 0xc8 });
        }
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn a_second_controllers_retry_survives_the_first_housekeeping_pass() -> io::Result<()> {
    let mut r = radio(RadioPolicy::CARD);
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    series(&mut s)?;
    let now = Instant::now();
    for (mac, late) in [(FIRST, false), (SECOND, true)] {
        s.r.setup_retry.insert(
            mac,
            SetupRetry {
                channel: 161,
                until: now + Duration::from_secs(30),
                late,
            },
        );
    }
    connect(&mut s, 2, SECOND, 2)?;
    s.expire_wifi(Instant::now())?;
    assert!(s.r.setup_retry.contains_key(&FIRST));
    assert!(!s.r.setup_retry.contains_key(&SECOND));
    assert!(!s.r.peers[&1].route.retry_late);
    assert!(s.r.peers[&2].route.retry_late);
    update(&mut s, Instant::now() + Duration::from_millis(40))?;
    assert!(!s.r.peers[&1].route.blocked);
    assert!(s.r.peers[&2].route.installed);
    s.r.close_reply_station()?;
    Ok(())
}
