// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn late_confirmation_and_first_input_recover_in_the_same_association() -> io::Result<()> {
    for confirmation in [true, false] {
        let policy = receiver("02e6").receiver_policy(42, 42)?;
        let mut radio = Wifi::new(
            AP,
            vec![6],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let metadata = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
        if confirmation {
            // Model a verified device that missed the first Security Complete.
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
            for data in [hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]), metadata.clone()] {
                s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
                drain(&mut s, 1)?;
            }
            let client = s.clients.0.get_mut(&1).unwrap();
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            client.link = Link::key_installed(3, Instant::now() - Duration::from_millis(1100));
            s.r.install_key(1, &[1; 16], 1)?;
            s.tick()?;
        } else {
            identify(&mut s, 1, FIRST, 1)?;
            let ep = s
                .clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            ep.start_request = Some(gip::RequestTimer::new(
                Instant::now() - Duration::from_millis(510),
            ));
            s.tick()?;
        }
        assert!(!s.clients.0[&1].connected());
        assert!(s.r.peers[&1].next_empty.is_none());
        s.expire_wifi(Instant::now())?;
        assert!(s.r.peers[&1].next_empty.is_some());
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        poll(&mut s, FIRST)?;
        if confirmation {
            assert_eq!(
                &s.r.io.frames.borrow().last().unwrap()[26..],
                crate::session::security_complete(0, 3)
            );
            s.wifi_packet(
                &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
                Instant::now(),
            )?;
            drain(&mut s, 1)?;
            s.wifi_packet(&mut encrypted(FIRST, 1, 1, &metadata), Instant::now())?;
            drain(&mut s, 1)?;
        }
        let input = gip::packet(0x20, 0, 1, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 1, 2, &input), Instant::now())?;
        assert!(s.clients.0[&1].input_ready());
        assert!(s.r.io.changes.borrow().is_empty());
        assert!(s.last_disconnect.is_none());
    }
    Ok(())
}

#[test]
fn saved_candidate_retries_encryption_on_preferred_channel_until_first_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![40, 6], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.start_pairing(Instant::now())?;
    s.pair.next_scan = Some(Instant::now());
    s.tick()?;
    assert_eq!(s.r.channel(), 6);
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
    let deadline = s.pair.until;
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let bond = s.bonds.credential(FIRST).unwrap();
    assert!(s.bonds.authorize(FIRST, bond, Instant::now())?);
    s.clients.0.get_mut(&1).unwrap().link =
        Link::key_installed(3, Instant::now() - Duration::from_secs(5));
    s.r.install_key(1, &[1; 16], 1)?;
    s.tick()?;
    assert!(s.r.peers.is_empty());
    assert_eq!(s.r.channel(), 40);
    assert_eq!(s.pair.feedback, Some(status::PairingFeedback::Verifying));
    assert_eq!(s.pair.until, deadline);
    assert!(!s.pair.accepts(Instant::now()));
    assert!(!s.bonds.invited(FIRST, Instant::now()));
    let mut other = bond;
    other.fingerprint[0] ^= 1;
    assert!(!s.bonds.authorize(FIRST, other, Instant::now())?);
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
    connect(&mut s, 1, SECOND, 2)?;
    assert_eq!(s.pair.feedback, Some(status::PairingFeedback::Verifying));
    connect(&mut s, 2, FIRST, 3)?;
    assert!(matches!(
        s.pair.feedback,
        Some(status::PairingFeedback::Paired { slot: 2, .. })
    ));
    assert_eq!(s.snapshot(Instant::now()).connected, 2);
    Ok(())
}

#[test]
fn verification_retry_respects_stop_and_expiry_without_moving_another_player() -> io::Result<()> {
    for stop in [true, false] {
        let mut radio = Wifi::new(AP, vec![40, 6], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        s.r.next_channel(false)?;
        connect(&mut s, 1, SECOND, 7)?;
        s.handle(Some(Event::Button), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        let bond = s.bonds.credential(FIRST).unwrap();
        assert!(s.bonds.authorize(FIRST, bond, Instant::now())?);
        s.clients.0.get_mut(&2).unwrap().link =
            Link::key_installed(3, Instant::now() - Duration::from_secs(5));
        s.tick()?;
        assert_eq!(s.pair.candidate, Some(FIRST));
        let expected = if stop {
            s.adapter_command("pair --stop", Instant::now(), Vec::new())?;
            status::PairingFeedback::Cancelled
        } else {
            s.pair.until = Instant::now();
            s.tick()?;
            status::PairingFeedback::TimedOut
        };
        assert_eq!(s.pair.candidate, None);
        assert!(s.clients.0[&1].connected());
        assert_eq!(s.r.channel(), 6);
        assert!(s.bonds.credential(FIRST) == Some(bond));
        connect(&mut s, 2, FIRST, 8)?;
        assert_eq!(s.pair.feedback, Some(expected));
    }
    Ok(())
}

#[test]
fn controller_powered_on_after_install_finds_the_saved_channel() -> io::Result<()> {
    let mode = Mode::Receiver {
        ifindex: 7,
        resume: None,
    };
    let mut scan = vec![36, 1, 40, 6, 44, 11];
    let first = mode.prefer_saved(&mut scan, Some(6));
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let start = Instant::now() - Duration::from_secs(10);
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([FIRST]));
    s.pair.reconnect_scan(start, first);
    s.tick()?;
    assert_eq!(s.r.channel(), 6);
    assert!(!s.pair.accepts(Instant::now()));
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), Instant::now())?;
    connect(&mut s, 1, FIRST, 7)?;
    assert!(s.pair.next_scan.is_none());
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn reconnect_scan_expiring_during_setup_restores_only_after_failure() -> io::Result<()> {
    for succeeds in [false, true] {
        let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        s.r.tune(44, false)?;
        s.pair
            .reconnect_scan(Instant::now(), ReconnectChannel::Candidate);
        identify(&mut s, 1, FIRST, 1)?;
        s.pair.until = Instant::now();
        s.tick()?;
        assert_eq!(s.r.channel(), 44);
        if succeeds {
            let input = gip::packet(0x20, 0, 1, &[0; 14]);
            s.wifi_packet(&mut encrypted(FIRST, 1, 2, &input), Instant::now())?;
            assert!(s.clients.0[&1].input_ready());
        }
        let timeout = s.r.peers[&1].last_seen + Duration::from_secs(2);
        assert_eq!(s.expire_wifi(timeout)?, succeeds);
        s.tick()?;
        assert_eq!(s.r.channel(), if succeeds { 44 } else { 36 });
        assert!(s.pair.next_scan.is_none());
        assert!(!s.pair.accepts(Instant::now()));
    }
    Ok(())
}

#[test]
fn loss_before_first_input_does_not_reserve_a_new_gamepad() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    identify(&mut s, 1, FIRST, 1)?;
    assert!(!s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    assert!(s.clients.0.is_empty());
    assert!(s.reconnects.0.iter().all(|p| p.pad.is_none()));
    Ok(())
}

#[test]
fn reconnect_in_another_slot_replaces_the_old_input_name() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.link_lost(1, "test")?;
    assert!(s.reconnects.0[0].pad.is_some());

    // Another player took slot 1 while the gamepad was disconnected.
    s.clients
        .0
        .insert(1, crate::session::Client::new(SECOND, Link::Encrypted));
    identify(&mut s, 2, FIRST, 2)?;
    let ep = &s.clients.0[&2].endpoints[&0];
    assert!(ep.pad.is_some() && ep.reserved_until.is_none());
    assert!(s.reconnects.0.is_empty());
    Ok(())
}

#[test]
fn rejoining_gamepad_expires_while_waiting_for_first_input() -> io::Result<()> {
    for tick_first in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        s.link_lost(1, "test")?;
        let paused = s.reconnects.0[0].pad.as_mut().unwrap();
        paused.pad.event_path = Some("/dev/input/event1".into());
        identify(&mut s, 1, FIRST, 2)?;
        let ep = s
            .clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        assert!(ep.reserved_until.is_some());
        assert!(ep.pad.as_ref().unwrap().event_path.is_some());
        ep.reserved_until = Some(Instant::now());
        if tick_first {
            s.tick()?;
            assert!(
                s.snapshot(Instant::now()).devices[0]
                    .endpoint
                    .event_path
                    .is_none()
            );
        }
        let input = gip::packet(0x20, 0, 1, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 2, 2, &input), Instant::now())?;
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 1);
        assert!(view.devices[0].endpoint.event_path.is_none());
        assert_eq!(view.devices[0].wireless.as_ref().unwrap().input_reports, 1);
    }
    Ok(())
}

#[test]
fn metadata_timeout_requests_one_fresh_association_only_for_a_saved_pad() -> io::Result<()> {
    for (saved, protected) in [(false, false), (true, false), (true, true)] {
        let mut radio = Wifi::new(AP, vec![11, 36], Recording::default());
        let mut bonds = Bonds::fixture([FIRST].into_iter().chain(saved.then_some(SECOND)));
        if !saved {
            bonds.invite(SECOND, Instant::now());
        }
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
        connect(&mut s, 1, FIRST, 1)?;
        if protected {
            begin_protected_discovery(&mut s, 2, SECOND, 2)?;
        } else {
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
            s.wifi_packet(&mut packet(SECOND, 0x1188, &hello), Instant::now())?;
        }
        let ep = s
            .clients
            .0
            .get_mut(&2)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        assert!(ep.request.is_some());
        ep.request = Some(expired_request());
        s.r.io.frames.borrow_mut().clear();
        s.tick()?;
        s.tick()?;
        assert!(s.clients.0[&1].input_ready());
        assert!(!s.r.peers.contains_key(&2));
        assert!(s.r.io.changes.borrow().is_empty());
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(saved));
        let reason = if protected {
            "(timed out waiting for protected metadata)"
        } else {
            "(timed out waiting for initial metadata)"
        };
        assert!(s.last_disconnect.as_deref().unwrap().ends_with(reason));
        if saved {
            assert_eq!(
                s.r.io.frames.borrow()[0],
                wire::frame(0xa0, AP, SECOND, &[1, 0])
            );
            connect(&mut s, 2, SECOND, 3)?;
            assert_eq!(s.snapshot(Instant::now()).connected, 2);
        }
    }
    Ok(())
}

#[test]
fn lost_association_reply_can_be_repeated_without_restarting_setup() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let link = s.clients.0[&1].link;
    let seen = s.r.peers[&1].last_seen;
    let mut retry = packet(FIRST, 0x0800, &[0; 14]);
    let later = now + Duration::from_millis(50);
    s.wifi_packet(&mut retry, later)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    assert_eq!(&s.r.io.frames.borrow()[1][24..], wire::ASSOC_RESPONSE);
    assert_eq!(s.clients.0[&1].last_association, now);
    assert!(s.clients.0[&1].link == link);
    assert_eq!(s.r.peers[&1].last_seen, seen);

    // After Hello, an early duplicate must not reset Identify or take
    // a wake from this pad.
    let hello = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), later)?;
    let sent = s.r.io.frames.borrow().len();
    s.wifi_packet(&mut retry, later)?;
    assert_eq!(s.r.io.frames.borrow().len(), sent);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    Ok(())
}

#[test]
fn setup_diagnostics_track_only_the_current_association() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.io.policy = RadioPolicy::CARD;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert!(s.r.peers[&1].setup_stage().contains("association reply"));
    poll(&mut s, FIRST)?;
    assert!(s.r.peers[&1].setup_stage().contains("QoS polls"));
    s.wifi_packet(&mut packet(FIRST, 0x1188, &[]), Instant::now())?;
    assert_eq!(s.r.peers[&1].setup_stage(), "received setup data");
    s.wifi_packet(&mut packet(FIRST, 0xa0, &[]), Instant::now())?;
    assert!(s.r.peers.is_empty());
    identify(&mut s, 1, FIRST, 1)?;
    assert_eq!(s.r.peers[&1].setup_stage(), "installed link key");
    Ok(())
}

#[test]
fn silent_association_releases_only_that_slot_before_authentication() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
    connect(&mut s, 1, FIRST, 1)?;
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
    let at = s.r.peers[&2].last_seen + Duration::from_secs(4);
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
    assert!(!s.expire_wifi(at - Duration::from_millis(1))?);
    assert!(s.r.peers.contains_key(&2));
    assert!(!s.expire_wifi(at)?);
    assert!(!s.r.peers.contains_key(&2));
    assert!(s.clients.0[&1].connected());
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[4..10], SECOND);
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), at)?;
    assert_eq!(s.r.peers[&2].mac, SECOND);
    Ok(())
}

#[test]
fn receiver_light_tracks_pairing_and_the_last_connected_pad() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    assert!(radio.indicator.is_none());
    let indicator = Arc::new(AtomicU8::new(2));
    radio.indicator = Some(indicator.clone());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let light = || indicator.load(Ordering::Relaxed);
    assert_eq!(light(), 2);
    s.handle(Some(Event::Button), Instant::now())?;
    assert_eq!(light(), 0);
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert_eq!(light(), 2);
    connect(&mut s, 1, FIRST, 1)?;
    assert_eq!(light(), 1);
    s.start_pairing(Instant::now())?;
    assert_eq!(light(), 0);
    connect(&mut s, 2, SECOND, 2)?;
    assert_eq!(light(), 0);
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert_eq!(light(), 1);
    s.remove(1, "power off")?;
    assert_eq!(light(), 1);
    s.remove(2, "power off")?;
    assert_eq!(light(), 2);
    Ok(())
}

#[test]
fn split_channel_saved_retry_keeps_the_other_controller_playing() -> io::Result<()> {
    for policy in [
        intel_43f0().card_policy(FULL_TX),
        intel_card().card_policy(FULL_TX),
        RadioPolicy::CARD,
    ] {
        let mut radio = Wifi::new(
            AP,
            vec![1],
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
        s.pair.close();
        let watch = Arc::new(
            nm::StationWatch::new(nm::Handoff::Separate(vec![1, 6, 11])).with_station(Some(149)),
        );
        let guard = interface::Guard::new(Some(watch.clone()));
        guard.transition(interface::Transition::Shared);
        s.confirm_channel(&guard);
        begin_security(&mut s, 1, FIRST)?;
        connect(&mut s, 2, SECOND, 2)?;
        s.confirm_channel(&guard);
        assert_eq!(watch.live_channel(), Some(1));

        // Only the first pad missed its security response. Request a
        // fresh association while the second keeps its link and counters.
        let ep = s
            .clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        ep.auth_deadline = Some(Instant::now());
        s.r.io.frames.borrow_mut().clear();
        s.tick()?;
        assert_eq!(
            *s.r.io.frames.borrow(),
            [wire::frame(0xa0, AP, FIRST, &[1, 0])]
        );
        assert_eq!(s.snapshot(Instant::now()).connected, 1);
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        let start = Instant::now() + Duration::from_millis(56);
        let at = |ms| start + Duration::from_millis(ms);
        let wake = || packet(FIRST, 0x11c8, &[1, 0]);
        s.wifi_packet(&mut wake(), at(0))?; // Pause
        // A busy submission costs the last early wake for Identify.
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        let input = |n| gip::packet(0x20, 0, n, &[0; 14]);
        for ms in [8, 16, 24, 32, 40, 48] {
            s.wifi_packet(&mut wake(), at(ms))?;
            let pn = ms / 8 + 2;
            s.wifi_packet(&mut encrypted(SECOND, 2, pn, &input(pn as u8)), at(ms))?;
        }
        assert_eq!(s.clients.0[&2].counters.unwrap()[0], 8);
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
        s.wifi_packet(&mut wake(), at(104))?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        let metadata = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
        s.wifi_packet(&mut encrypted(FIRST, 9, 1, &metadata), at(112))?;
        s.wifi_packet(&mut encrypted(FIRST, 9, 2, &input(1)), at(120))?;
        s.confirm_channel(&guard);
        assert_eq!(s.snapshot(at(120)).connected, 2);
        assert!(s.pair.opened_at.is_none());
        assert_eq!(watch.station_channel(1), 149);
        assert_eq!(watch.live_channel(), Some(1));
        assert!(s.r.io.changes.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn two_players_replay_rejection_silent_loss_and_reconnection() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let view = s.snapshot(Instant::now());
    assert_eq!(view.connected, 2);
    assert!(view.transport == Some(status::Transport::Wifi));
    assert_eq!(view.channel, Some(36));
    assert!(view.usb.is_none());
    let press = gip::packet(7, SYSTEM, 4, &[1, 0x5b]);
    let release = gip::packet(7, SYSTEM, 5, &[0, 0x5b]);
    let old = encrypted(FIRST, 1, 3, &press);
    let mut tampered = encrypted(FIRST, 1, 5, &press);
    *tampered.last_mut().unwrap() ^= 1;
    for mut frame in [
        old.clone(),
        encrypted(FIRST, 1, 4, &release),
        old.clone(),
        tampered,
        encrypted(FIRST, 2, 6, &press),
        packet(FIRST, 0x1188, &press),
        packet(FIRST, 0xa0, &[1, 0]),
        packet(FIRST, 0, &[0; 14]),
    ] {
        s.wifi_packet(&mut frame, Instant::now())?;
    }
    let events = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .pad
        .as_mut()
        .unwrap()
        .take_events();
    let guide = events
        .iter()
        .filter(|e| e.code() == evdev::KeyCode::BTN_MODE.0)
        .map(|e| e.value())
        .collect::<Vec<_>>();
    assert_eq!(guide, [1, 0]);
    assert_eq!(s.clients.0[&1].counters.unwrap()[0], 4);
    assert_eq!(s.clients.0[&2].counters.unwrap()[0], 2);

    let later = Instant::now() + Duration::from_secs(3);
    let sent = s.r.io.frames.borrow().len();
    let polls = s.r.peers[&2].polls;
    s.wifi_packet(&mut packet(SECOND, 0x11c8, &[0, 0]), later)?;
    assert_eq!(s.r.peers[&2].polls, polls + 1);
    assert_eq!(s.r.io.frames.borrow().len(), sent + 1);
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[..2], &[0xc8, 2]);
    s.wifi_packet(&mut old.clone(), later)?;
    // Losing one player while the other still polls is not a radio stall.
    assert!(!s.expire_wifi(later)?);
    assert_eq!(s.r.peers.len(), 1);
    assert_eq!(s.r.peers[&2].mac, SECOND);
    connect(&mut s, 1, FIRST, 3)?;
    s.wifi_packet(&mut old.clone(), Instant::now())?;
    assert_eq!(s.clients.0[&1].counters.unwrap()[0], 2);
    Ok(())
}

#[test]
fn reconnect_matches_dongle_sequence_and_prioritizes_identify() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let mut assoc = packet(FIRST, 0, &[0x10, 0x0f, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    s.wifi_packet(&mut assoc, Instant::now())?;
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[7, 0]), Instant::now())?;
    s.wifi_packet(&mut packet(FIRST, 0x40, &[0; 12]), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    for _ in 0..63 {
        poll(&mut s, FIRST)?;
    }
    let identity = hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &identity), Instant::now())?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[..2], &[0xc8, 2]);
    poll(&mut s, FIRST)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(frames.len(), 66);
    for (i, frame) in frames[1..65].iter().enumerate() {
        assert_eq!(&frame[..2], &[0xc8, 2]);
        assert_eq!(u16::from_le_bytes([frame[22], frame[23]]) >> 4, i as u16);
        assert_eq!(&frame[24..], [0, 0]);
    }
    let identify = frames.last().unwrap();
    assert_eq!(&identify[..4], [0x88, 2, 160, 0]);
    assert_eq!(&identify[4..10], FIRST);
    assert_eq!(&identify[10..16], AP);
    assert_eq!(&identify[16..22], AP);
    assert_eq!(&identify[22..], [0, 4, 6, 0, 4, 0x20, 1, 0]);
    Ok(())
}

#[test]
fn repeated_radio_frame_cannot_advance_setup_or_drain_the_next_command() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let mut frame = packet(FIRST, 0x1188, &hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]));
    frame[8 + 24] = 1;
    s.wifi_packet(&mut frame, now)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    frame[8 + 1] |= 8; // same MPDU, radio retry flag
    s.wifi_packet(&mut frame, now)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    assert_eq!(s.clients.0[&1].wireless(now).packets, 1);
    poll(&mut s, FIRST)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [4, SYSTEM, 1, 0]
    );
    // A retry can be the first copy received on a different TID or sequence.
    frame[8 + 24] = 2;
    s.wifi_packet(&mut frame, now)?;
    frame[8 + 22] = 16;
    s.wifi_packet(&mut frame, now)?;
    assert_eq!(s.clients.0[&1].wireless(now).packets, 3);
    Ok(())
}

#[test]
fn original_pad_can_signal_start_without_exposing_plaintext_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let report = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    for message in [
        hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]),
        gip::packet(4, SYSTEM, 1, &metadata::gamepad_example((1, 1), 14, false)),
    ] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &message), Instant::now())?;
        drain(&mut s, 1)?;
    }
    assert!(s.clients.0[&1].endpoints[&0].start_request.is_some());
    for wrong in [
        gip::packet(0x20, 1, 1, &[0; 14]),
        gip::packet(0x20, SYSTEM, 1, &[0; 14]),
        gip::packet(0x20, 0, 1, &[0; 13]),
        report[..17].to_vec(),
    ] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &wrong), Instant::now())?;
    }
    assert!(s.clients.0[&1].endpoints[&0].security.is_none());
    for message in [&report, &report, &gip::packet(3, SYSTEM, 4, &[0x80])] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, message), Instant::now())?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.security.is_some() && ep.start_request.is_none());
        assert!(ep.pad.is_none() && s.r.peers[&1].key.is_none());
        assert_eq!(ep.security_sequence, 1);
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 0);
        assert_eq!(view.devices[0].wireless.as_ref().unwrap().input_reports, 0);
    }
    drain(&mut s, 1)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f.get(26..), Some([5, SYSTEM, _, 1, 1])))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn setup_ack_uses_the_requesting_wake_even_when_the_next_poll_is_lost() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let request = gip::packet(6, SYSTEM | 0x10, 4, &[0, 0xc1, 0, 1, 0, 0]);
    let mut frame = packet(FIRST, 0x1188, &request);
    s.wifi_packet(&mut frame, Instant::now())?;
    let ack = [1, SYSTEM, 4, 9, 0, 6, SYSTEM, 6, 0, 0, 0, 0, 0];
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], ack);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    // A busy packet socket keeps the ACK at the head for the next poll.
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut frame, Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    poll(&mut s, FIRST)?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], ack);
    Ok(())
}

#[test]
fn radio_switch_preserves_two_gamepads_and_requires_fresh_protected_input() -> io::Result<()> {
    use crate::gamepad::Pad;
    use crate::session::gamepads::tests::switch;
    use std::os::unix::net::UnixDatagram;

    let mut dongle = Wifi::new(AP, vec![44], Recording::default());
    let mut card = Wifi::new(AP, vec![36], Recording::default());
    let start = || Bonds::fixture([FIRST, SECOND]);
    let mut outgoing = Session::new(&mut dongle, false, Instant::now(), start());
    let mut incoming = Session::new(&mut card, false, Instant::now(), start());
    let mut readers = Vec::new();
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        connect(&mut outgoing, slot, mac, slot)?;
        let ep = outgoing
            .clients
            .0
            .get_mut(&slot)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        let (dev, reader) = UnixDatagram::pair()?;
        dev.set_nonblocking(true)?;
        reader.set_nonblocking(true)?;
        let mut pad = Pad::with_test_fd(ep.pad.as_ref().unwrap().profile, dev.into());
        pad.event_path = Some(format!("/dev/input/event{slot}"));
        pad.auxiliary(crate::gamepad::AuxiliaryInput::Guide(true))?;
        assert!(reader.recv(&mut [0; 128])? > 0);
        ep.pad = Some(pad);
        readers.push(reader);
    }
    // One player was already offline before the radio switch.
    outgoing.link_lost(1, "test")?;
    let until = outgoing.reconnects.0[0].pad.as_ref().unwrap().until;
    switch(AP, &mut outgoing, &mut incoming)?;
    drop(outgoing);
    assert_eq!(incoming.snapshot(Instant::now()).connected, 0);
    assert!(incoming.reconnects.0[0].pad.as_ref().unwrap().until <= until);
    let mut bytes = [0; 2048];
    for reader in &readers {
        let n = reader.recv(&mut bytes)?;
        let size = size_of::<evdev::InputEvent>();
        assert!(n > 2 * size);
        assert!(
            bytes[..n]
                .chunks_exact(size)
                .all(|event| event[size - 4..] == [0; 4])
        );
    }
    for (slot, mac) in [(2, SECOND), (1, FIRST)] {
        let reader = &readers[usize::from(slot - 1)];
        begin_protected_discovery(&mut incoming, slot, mac, slot + 5)?;
        let input = gip::packet(0x20, 0, 3, &[0x10; 14]);
        incoming.wifi_packet(&mut encrypted(mac, slot, 10, &input), Instant::now())?;
        incoming.wifi_packet(&mut packet(mac, 0x1188, &input), Instant::now())?;
        assert!(incoming.clients.0[&slot].endpoints[&0].pad.is_none());
        assert_eq!(
            reader.recv(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let metadata = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
        incoming.wifi_packet(&mut encrypted(mac, slot + 5, 1, &metadata), Instant::now())?;
        assert!(!incoming.clients.0[&slot].connected());
        incoming.wifi_packet(&mut encrypted(mac, slot + 5, 2, &input), Instant::now())?;
        assert!(reader.recv(&mut bytes)? > 0);
        assert!(incoming.clients.0[&slot].connected());
    }
    let snapshot = incoming.snapshot(Instant::now());
    assert_eq!(snapshot.connected, 2);
    assert_eq!(
        snapshot.devices[0].endpoint.event_path.as_deref(),
        Some("/dev/input/event1")
    );
    assert_eq!(
        snapshot.devices[1].endpoint.event_path.as_deref(),
        Some("/dev/input/event2")
    );
    let mut back = Wifi::new(AP, vec![36], Recording::default());
    let mut restored = Session::new(&mut back, false, Instant::now(), start());
    switch(AP, &mut incoming, &mut restored)?;
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        let reader = &readers[usize::from(slot - 1)];
        reader.recv(&mut bytes)?; // release on the return switch
        connect(&mut restored, slot, mac, slot + 10)?;
        assert!(reader.recv(&mut bytes)? > 0);
    }
    Ok(())
}
