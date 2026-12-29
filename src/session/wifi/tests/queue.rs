// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn mt7922_stereo_yields_to_pairing_but_survives_a_saved_controller_join() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44, 1], Recording::default());
    radio.io.policy = mt7922_card().card_policy(TxCapabilities {
        stereo_rates: [false, true],
        ..FULL_TX
    });
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    assert!(!s.playback_rate_active());
    let headset = |format: u8| -> io::Result<crate::session::Endpoint> {
        let mut audio = crate::audio::Audio::new(&[0, format], (0, 0), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 0, format], now);
        audio.attach_test_pipes(None, Some(std::fs::File::open("/dev/zero")?), now);
        audio.capture(&1536u16.to_le_bytes(), now);
        Ok(crate::session::Endpoint {
            audio: Some(audio),
            ..Default::default()
        })
    };
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .insert(1, headset(5)?);
    assert!(!s.playback_rate_active());
    for code in [5, 9] {
        let mut audio = crate::audio::Audio::new(&[code, code], (0x045e, 0x0111), now).unwrap();
        audio.tick(now)?;
        audio.control(&[1, if code == 9 { 4 } else { 5 }], now);
        audio.attach_test_pipes(None, Some(std::fs::File::open("/dev/zero")?), now);
        audio.control(&[0, 4, 0, 80, 80], now);
        s.clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&1)
            .unwrap()
            .audio = Some(audio);
        assert!(s.playback_rate_active());
        s.r.peers.get_mut(&1).unwrap().setup = true;
        assert!(!s.playback_rate_active());
        s.r.peers.get_mut(&1).unwrap().setup = false;
    }
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .insert(1, headset(16)?);
    assert!(s.playback_rate_active());
    s.r.selected = 1;
    assert!(!s.playback_rate_active());
    s.r.selected = 0;
    s.pair.start(now);
    assert!(!s.playback_rate_active());
    s.pair.close();
    assert!(s.playback_rate_active());
    connect(&mut s, 2, SECOND, 2)?;
    assert!(s.playback_rate_active());
    s.expire_wifi(Instant::now())?;
    assert!(s.playback_rate_active());
    s.clients
        .0
        .get_mut(&2)
        .unwrap()
        .endpoints
        .insert(2, headset(16)?);
    s.clients.0.get_mut(&1).unwrap().endpoints.remove(&1);
    assert!(s.playback_rate_active());
    s.r.io.policy = RadioPolicy::REFERENCE;
    assert!(!s.playback_rate_active());
    s.r.io.policy = mt7922_card().card_policy(FULL_TX);
    s.clients.0.get_mut(&2).unwrap().endpoints.remove(&2);
    assert!(!s.playback_rate_active());
    Ok(())
}

#[test]
fn only_a_fresh_uplink_services_its_own_protected_queue() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    let command = gip::packet(5, SYSTEM, 8, &[1]);
    s.r.gip(1, FIRST, true, &command)?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    for mut bad in [
        encrypted(FIRST, 1, 2, &input), // replay
        encrypted(FIRST, 2, 3, &input), // wrong key
        packet(FIRST, 0x1188, &input),  // wrong protection
    ] {
        s.wifi_packet(&mut bad, Instant::now())?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    poll(&mut s, SECOND)?;
    assert_eq!(s.r.io.frames.borrow()[0][0], 0xc8);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    let mut sent = s.r.io.frames.borrow()[1].clone();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    assert_eq!(&header[..2], &[0x88, 0x42]);
    assert_eq!(&header[24..], [6, 0]);
    assert_eq!(&header[4..10], FIRST);
    assert_eq!(
        ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
        command
    );
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn sequence_wrap_and_confirmation_do_not_leak_cleartext_or_drop_protected_frames() -> io::Result<()>
{
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.associate(1, FIRST)?;
    radio.peers[&1].sequence.set(0xfff0);
    radio.received(1, Instant::now(), &[])?;
    radio.gip(1, FIRST, false, &crate::session::security_complete(0, 3))?;
    radio.install_key(1, &[9; 16], 1)?;
    radio.enable_encryption(1, FIRST)?;
    let identify = [4, SYSTEM, 1, 0];
    radio.gip(1, FIRST, true, &identify)?;
    radio.enable_encryption(1, FIRST)?;
    radio.received(1, Instant::now(), &[])?;
    radio.received(1, Instant::now(), &[4, SYSTEM, 2, 1, 1])?;
    let frames = radio.io.frames.borrow();
    assert_eq!(frames.len(), 6);
    assert_eq!(&frames[1][22..24], &[0xf0, 0xff]);
    assert_eq!(&frames[2][24..], &wire::ENCRYPT_CONFIRM);
    assert_eq!(frames[2], frames[3]);
    assert_eq!(&frames[4][..2], &[0x88, 0x42]);
    assert_eq!(&frames[4][22..24], &[0, 0]);
    assert_eq!(&frames[5][..2], &[0xc8, 2]);
    assert_eq!(&frames[5][22..24], &[16, 0]);
    Ok(())
}

#[test]
fn split_channel_setup_uses_the_next_burst_without_waiting_forever() -> io::Result<()> {
    for policy in [
        intel_43f0().card_policy(FULL_TX),
        intel_card().card_policy(FULL_TX),
        RadioPolicy::CARD,
    ] {
        for gap in [true, false] {
            let io = Recording {
                policy,
                ..Recording::default()
            };
            let mut peer = Peer::new(AP, FIRST, policy.delivery);
            let start = peer.last_seen + Duration::from_millis(56);
            let at = |ms| start + Duration::from_millis(ms);
            for ms in [0, 8, 16, 24] {
                peer.respond(&io, at(ms), false, true)?;
            }
            io.frames.borrow_mut().clear();
            let ack = [1, SYSTEM, 3, 9, 0, 6, SYSTEM, 90, 0, 0, 0, 0, 0];
            let complete = crate::session::security_complete(0, 4);
            peer.terminator = Some((6, 3));
            peer.queue(AP, false, &ack)?;
            peer.queue(AP, false, &complete)?;
            let seq = peer.sequence.get();
            for ms in (32..if gap { 56 } else { 104 }).step_by(8) {
                peer.respond(&io, at(ms), false, true)?;
            }
            assert_eq!(peer.sequence.get(), seq);
            assert!(io.frames.borrow().is_empty());
            // With or without another gap, drain in sequence. A busy
            // submission cannot consume the ACK or release the next frame.
            io.error.set(Some(nix::libc::ENOBUFS));
            peer.respond(&io, at(104), false, true)?;
            assert_eq!(peer.pending.borrow().len(), 2);
            peer.respond(&io, at(112), false, true)?;
            assert_eq!(&io.frames.borrow()[0][26..], &ack);
            peer.respond(&io, at(120), false, true)?;
            if gap {
                assert_eq!(io.frames.borrow().len(), 1);
                peer.respond(&io, at(176), false, true)?;
            }
            assert_eq!(&io.frames.borrow()[1][26..], complete);
            assert!(peer.pending.borrow().is_empty());
        }
    }
    Ok(())
}

#[test]
fn split_channel_sends_host_fragments_immediately_but_finishes_early_in_a_burst() -> io::Result<()>
{
    let io = Recording::default();
    let mut peer = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    let start = peer.last_seen + Duration::from_millis(56);
    let at = |ms| start + Duration::from_millis(ms);
    let mut tx = gip::Reliable::start(6, SYSTEM, 4, vec![0; 274], start)?;
    for (ms, offset) in [0, 8, 16, 24, 32]
        .into_iter()
        .zip([58u16, 116, 174, 232, 274])
    {
        peer.queue(AP, false, tx.packet())?;
        peer.respond(&io, at(ms), true, true)?;
        assert_eq!(&io.frames.borrow().last().unwrap()[26..], tx.packet());
        let [lo, hi] = offset.to_le_bytes();
        tx.acknowledge(4, &[0, 6, SYSTEM, lo, hi, 0, 0, 58, 0], at(ms));
    }
    assert_eq!(tx.progress(), (274, 274));
    peer.queue(AP, false, tx.packet())?;
    for ms in [40, 48] {
        peer.respond(&io, at(ms), true, true)?;
    }
    assert_eq!(io.frames.borrow().len(), 5);
    peer.respond(&io, at(104), true, true)?;
    assert_eq!(&io.frames.borrow()[5][26..], tx.packet());
    Ok(())
}

#[test]
fn retry_spaces_only_empty_setup_replies_on_host_managed_radios() -> io::Result<()> {
    for (policy, product) in [
        (receiver("02e6").receiver_policy(42, 42)?, 0x02d1),
        (receiver("02fe").receiver_policy(42, 42)?, 0x02ea),
        (intel_43f0().card_policy(FULL_TX), 0x02d1),
        (mt7922_card().card_policy(FULL_TX), 0x02d1),
        (RadioPolicy::CARD, 0x02ea),
        (intel_card().card_policy(FULL_TX), 0x02d1),
    ] {
        let mut radio = Wifi::new(
            AP,
            vec![6],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_pad_security(&mut s, 1, FIRST, product)?;
        let wake = || packet(FIRST, 0x11c8, &[1, 0]);
        let before = Instant::now();
        s.expire_wifi(before)?;
        assert!(s.r.peers[&1].next_empty.is_none());
        let at = before + Duration::from_millis(110);
        tick_security(&mut s, at)?;
        s.expire_wifi(at)?;
        let host = policy.delivery == ControllerDelivery::HostManaged;
        assert_eq!(s.r.peers[&1].next_empty.is_some(), host);
        s.r.io.frames.borrow_mut().clear();
        for ms in [0, 8, 16, 24] {
            s.wifi_packet(&mut wake(), at + Duration::from_millis(ms))?;
        }
        let frames = s.r.io.frames.borrow();
        assert_eq!(&frames[0][26..30], &[6, 0x30, 1, 58]);
        assert_eq!(frames.len(), 1 + usize::from(host));
        assert_eq!(s.r.peers[&1].last_seen, at + Duration::from_millis(24));
        assert!(s.r.peers[&1].setup);
    }
    Ok(())
}

#[test]
fn receiver_setup_spacing_never_delays_either_pads_pending_commands() -> io::Result<()> {
    let policy = receiver("02e6").receiver_policy(42, 42)?;
    let mut radio = Wifi::new(
        AP,
        vec![6],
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
    begin_security(&mut s, 1, FIRST)?;
    begin_security(&mut s, 2, SECOND)?;
    let at = Instant::now() + Duration::from_millis(110);
    tick_security(&mut s, at)?;
    s.expire_wifi(at)?;
    assert!(s.r.peers[&1].next_empty.is_some());
    assert!(s.r.peers[&2].next_empty.is_none());
    drain(&mut s, 1)?;
    s.r.io.frames.borrow_mut().clear();
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), at)?;
    }
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    for mac in [SECOND, FIRST] {
        let reply = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
        s.wifi_packet(
            &mut packet(mac, 0x1188, &reply),
            at + Duration::from_millis(8),
        )?;
        let frames = s.r.io.frames.borrow();
        let ack = frames.last().unwrap();
        assert_eq!(&ack[4..10], &mac);
        assert_eq!(&ack[26..30], &[1, SYSTEM, 7, 9]);
    }
    for mac in [FIRST, SECOND] {
        s.wifi_packet(
            &mut packet(mac, 0x11c8, &[1, 0]),
            at + Duration::from_millis(16),
        )?;
        let frames = s.r.io.frames.borrow();
        let read = frames.last().unwrap();
        assert_eq!(&read[4..10], &mac);
        assert_eq!(&read[26..30], &[6, 0x30, 2, 14]);
        assert!(s.r.io.last_setup.get());
    }
    assert_eq!(s.r.io.frames.borrow().len(), 6);
    assert!(!s.r.io.rates.borrow().iter().any(|&driver| driver));
    Ok(())
}

#[test]
fn simultaneous_handshakes_keep_each_pads_own_ack_window() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    radio.shared = true;
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    begin_security(&mut s, 1, FIRST)?;
    s.expire_wifi(Instant::now())?;
    assert!(s.r.peers[&1].next_empty.is_none());
    begin_pad_security(&mut s, 2, SECOND, 0x02ea)?;
    let at = Instant::now();
    s.expire_wifi(at)?;
    s.r.io.frames.borrow_mut().clear();
    for ms in [0, 8] {
        for mac in [FIRST, SECOND] {
            s.wifi_packet(
                &mut packet(mac, 0x11c8, &[1, 0]),
                at + Duration::from_millis(ms),
            )?;
        }
    }
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    for (slot, mac) in [(2, SECOND), (1, FIRST)] {
        let reply = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
        s.wifi_packet(
            &mut packet(mac, 0x1188, &reply),
            at + Duration::from_millis(16),
        )?;
        let frames = s.r.io.frames.borrow();
        let ack = frames.last().unwrap();
        assert_eq!(&ack[4..10], &mac);
        assert_eq!(&ack[26..30], &[1, SYSTEM, 7, 9]);
        assert!(s.r.io.last_setup.get());
        assert_eq!(s.clients.0[&slot].endpoints[&0].security_sequence, 2);
    }
    Ok(())
}

#[test]
fn shared_contention_spaces_empty_replies_without_delaying_setup() -> io::Result<()> {
    let original = (0x02d1, 1, 0, 14, metadata::SAMPLE.to_vec());
    for (product, major, minor, size, descriptor) in [original].into_iter().chain(v2_gamepads()) {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.shared = true;
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 1)?;
        assert!(s.r.peers[&1].next_empty.is_none());
        let identity = hello(0, 0x045e, product, [major, minor, 0, 0]);
        let identify = gip::packet(4, SYSTEM, 2, &descriptor);
        let (version, query, reply) = if product == 0x02d1 {
            (1, gip::packet(4, SYSTEM, 7, &[]), identify.clone())
        } else {
            (2, gip::packet(0x1e, 0x30, 7, &[0]), capabilities_reply())
        };
        begin_discovery_for(&mut s, 2, SECOND, 2, version, &identity, &identify)?;
        drain(&mut s, 2)?;
        let start = Instant::now();
        s.expire_wifi(start)?;
        s.r.io.frames.borrow_mut().clear();
        let wake = || packet(SECOND, 0x11c8, &[1, 0]);
        s.wifi_packet(&mut wake(), start)?;
        let next = start + Duration::from_millis(8);
        s.wifi_packet(&mut wake(), next)?;
        assert_eq!(s.r.peers[&2].last_seen, next);
        assert_eq!(s.r.io.frames.borrow().len(), 1);
        assert!(s.r.io.last_setup.get());
        // The empty-reply deadline must not hold back a protected command.
        s.r.gip(2, SECOND, true, &query)?;
        s.wifi_packet(&mut wake(), start + Duration::from_millis(16))?;
        assert_eq!(s.r.io.frames.borrow().len(), 2);
        assert!(s.r.io.last_setup.get());
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 1, &reply),
            start + Duration::from_millis(24),
        )?;
        s.wifi_packet(&mut wake(), start + Duration::from_millis(32))?;
        let input = gip::packet(0x20, 0, 1, &vec![0; usize::from(size)]);
        s.wifi_packet(
            &mut encrypted(SECOND, 2, 2, &input),
            start + Duration::from_millis(40),
        )?;
        s.expire_wifi(start + Duration::from_millis(48))?;
        assert!(s.clients.0[&2].input_ready(), "product {product:04x}");
        s.wifi_packet(&mut wake(), start + EMPTY_INTERVAL)?;
        assert!(!s.r.io.last_setup.get());
        assert!(s.clients.0[&1].input_ready());
    }
    Ok(())
}

#[test]
fn joining_player_cancels_pending_recovery_before_the_next_tick() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy: mt7922_card().card_policy(FULL_TX),
            ..Recording::default()
        },
    );
    assert!(radio.associate(1, FIRST)?);
    let p = radio.peers.get_mut(&1).unwrap();
    p.setup = false;
    p.update_recovery(1, p.last_seen, true);
    let ms = Duration::from_millis;
    let mut now = p.last_seen;
    for _ in 0..4 {
        p.recovery.wake(ms(8));
    }
    for seq in [1, 9, 17, 25] {
        let previous = now;
        now += ms(65);
        p.more_data = true;
        p.respond(&radio.io, now, false, false)?;
        p.observe_input(1, now, previous, seq);
    }
    assert!(p.precise_wake());
    assert!(radio.associate(2, SECOND)?);
    let before = radio.io.single_attempt_nulls.get();
    let p = radio.peers.get_mut(&1).unwrap();
    assert!(!p.learning && !p.precise_wake());
    p.wake_timeout(&radio.io, now + ms(61), ms(5))?;
    assert_eq!(radio.io.single_attempt_nulls.get(), before);
    assert!(p.next_empty.is_some());
    assert_eq!(p.last_seen, now);
    Ok(())
}

#[test]
fn delayed_series_null_is_one_shot_and_never_spends_a_command() -> io::Result<()> {
    let io = Recording::default();
    let mut peer = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    peer.setup = false;
    peer.series_default = true;
    let ms = Duration::from_millis;
    for _ in 0..4 {
        peer.recovery.wake(ms(8));
    }
    let mut at = peer.last_seen + ms(65);
    peer.respond(&io, at, false, false)?;
    assert_eq!(peer.wake_timeout(&io, at + ms(60), ms(5))?, ms(1));
    assert_eq!(io.single_attempt_nulls.get(), 1);
    peer.wake_timeout(&io, at + ms(61), ms(5))?;
    peer.wake_timeout(&io, at + ms(62), ms(5))?;
    assert_eq!(io.single_attempt_nulls.get(), 2);
    assert_eq!(peer.last_seen, at);
    assert_eq!(peer.sequence.get(), 0x20);

    // An early regular wake cancels the prediction. A missed deadline
    // also expires without sending or rescheduling anything.
    at += ms(65);
    peer.respond(&io, at, false, false)?;
    peer.respond(&io, at + ms(8), false, false)?;
    peer.wake_timeout(&io, at + ms(61), ms(5))?;
    assert_eq!(io.single_attempt_nulls.get(), 4);
    at += ms(73);
    peer.respond(&io, at, false, false)?;
    peer.wake_timeout(&io, at + ms(65), ms(5))?;
    assert_eq!(io.single_attempt_nulls.get(), 5);

    at += ms(65);
    peer.respond(&io, at, false, false)?;
    peer.queue(AP, false, &[5, SYSTEM, 7, 1, 1])?;
    peer.wake_timeout(&io, at + ms(61), ms(5))?;
    assert_eq!(io.single_attempt_nulls.get(), 6);
    assert_eq!(peer.pending.borrow().len(), 1);
    at += ms(65);
    peer.respond(&io, at, false, false)?;
    assert!(peer.pending.borrow().is_empty());
    assert_eq!(io.frames.borrow().last().unwrap()[0], 0x88);
    let sequence = peer.sequence.get();
    io.error.set(Some(nix::libc::ENOBUFS));
    peer.wake_timeout(&io, at + ms(61), ms(5))?;
    assert_eq!(peer.sequence.get(), sequence);
    assert_eq!(peer.last_seen, at);
    Ok(())
}

#[test]
fn only_empty_replies_are_spaced_after_discovery() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    begin_protected_discovery(&mut s, 2, SECOND, 2)?;
    drain(&mut s, 2)?;
    let start = Instant::now();
    s.expire_wifi(start)?;
    s.r.io.frames.borrow_mut().clear();
    let wake = |mac| packet(mac, 0x11c8, &[1, 0]);
    let before = start + Duration::from_millis(8);
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut wake(mac), start)?;
        s.wifi_packet(&mut wake(mac), before)?;
        assert_eq!(
            s.r.peers[&s.clients.existing_slot(mac).unwrap()].last_seen,
            before
        );
    }
    // The other pad is still starting. It must receive both replies.
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    // Preserve the MT7922's measured keepalive spacing and distinct
    // traffic IDs even when other radios need compatibility fallbacks.
    assert_eq!(&s.r.io.frames.borrow()[0][24..26], &[0, 0]);
    s.wifi_packet(&mut wake(FIRST), start + Duration::from_millis(61))?;
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    let sequence = s.r.peers[&1].sequence.get();
    s.r.gip(1, FIRST, true, &[5, SYSTEM, 7, 1, 1])?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    let next = start + Duration::from_millis(61);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), next)?;
    assert_eq!(s.clients.0[&1].wireless(next).input_reports, 2);
    {
        let sent = s.r.io.frames.borrow();
        assert_eq!(sent.len(), 4);
        assert_eq!(&sent[3][..2], &[0x88, 0x42]);
        assert_eq!(&sent[3][22..24], &sequence.to_le_bytes());
        assert_eq!(&sent[3][24..26], &[6, 0]);
    }
    // A full socket hasn't delivered the keepalive. Retry on the next wake.
    let due = start + Duration::from_millis(62);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut wake(FIRST), due)?;
    assert_eq!(s.r.io.error.get(), None);
    s.wifi_packet(&mut wake(FIRST), due + Duration::from_millis(8))?;
    assert_eq!(s.r.io.frames.borrow().len(), 5);
    Ok(())
}

#[test]
fn polling_counts_fresh_data_and_polls_once_per_controller() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    s.r.io.frames.borrow_mut().clear();
    for n in 1..=125 {
        let at = now + Duration::from_millis(n * 8);
        let input = gip::packet(0x20, 0, n as u8, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 1, n + 2, &input), at)?;
        // A duplicate with More Data set cannot open a second window
        // or bring forward the empty reply on the next ordinary poll.
        let mut replay = encrypted(FIRST, 1, n + 2, &input);
        replay[8 + 1] |= 0x20;
        s.wifi_packet(&mut replay, at)?;
        s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), at)?;
        s.wifi_packet(&mut packet(SECOND, 0x19c8, &[1, 0]), at)?;
    }
    let view = s.snapshot(now + Duration::from_secs(1));
    let tray = s.controllers(now + Duration::from_secs(1));
    assert_eq!(tray.channel, Some(36));
    assert_eq!(tray.controllers.len(), 2);
    for (pad, reports) in tray.controllers.iter().zip([125, 0]) {
        let rates = pad.rates.as_ref().unwrap();
        assert_eq!((rates.wake_hz, rates.input_hz), (125, reports));
    }
    let data = serde_json::to_vec(&view)?;
    let view: status::Snapshot = serde_json::from_slice(&data)?;
    for (device, reports) in view.devices.iter().zip([125., 0.]) {
        let rate = device
            .wireless
            .as_ref()
            .unwrap()
            .wifi_polling
            .as_ref()
            .unwrap();
        assert_eq!((rate.wake_hz, rate.report_hz), (125., reports));
        assert_eq!((rate.intervals, rate.p95_us), (124, 8000));
    }
    // At 8 ms per wake, an empty response is due once every eight wakes.
    // The idle controller and the streaming controller have independent timers.
    let replies = s.r.io.frames.borrow();
    for mac in [FIRST, SECOND] {
        let empty = replies.iter().filter(|f| f[0] == 0xc8 && f[4..10] == mac);
        assert_eq!(empty.count(), 16);
    }
    Ok(())
}

#[test]
fn inactive_status_retires_only_the_reporting_gamepad() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    let inactive = gip::packet(3, SYSTEM, 4, &[0]);
    let accessory = gip::packet(3, SYSTEM | 1, 4, &[0]);
    for mut frame in [
        packet(FIRST, 0x1188, &inactive),
        encrypted(FIRST, 1, 2, &inactive), // stale packet number
        encrypted(FIRST, 1, 3, &accessory),
    ] {
        s.wifi_packet(&mut frame, Instant::now())?;
        assert!(s.clients.0[&1].input_ready());
    }
    s.wifi_packet(&mut encrypted(FIRST, 1, 4, &inactive), Instant::now())?;
    assert!(!s.clients.0.contains_key(&1));
    assert!(s.r.io.frames.borrow().iter().all(|f| f[0] != 0xa0));
    assert!(s.reconnects.0[0].pad.is_some());
    let view = s.snapshot(Instant::now());
    assert_eq!(
        view.offline[0].history.recent_disconnects[0].reason,
        "controller reported inactive status"
    );
    assert!(!s.expire_wifi(Instant::now())?);
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(SECOND, 2, 3, &input), Instant::now())?;
    assert_eq!(s.clients.0[&2].wireless(Instant::now()).input_reports, 2);
    Ok(())
}

#[test]
fn polling_survives_timeout_and_reauthentication_without_counting_outage() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    for n in 1..=125 {
        let input = gip::packet(0x20, 0, n as u8, &[0; 14]);
        s.wifi_packet(
            &mut encrypted(FIRST, 1, n + 2, &input),
            now + Duration::from_millis(8 * n),
        )?;
    }
    // Two seconds without a wake triggered the loss. They must not dilute the
    // preceding good second, nor be passed off as part of the next session.
    let lost = now + Duration::from_secs(3);
    assert!(s.expire_wifi(lost)?);
    assert!(!s.expire_wifi(lost)?);
    let offline = serde_json::to_value(s.snapshot(lost))?;
    let rate = &offline["offline"][0]["recent_disconnects"][0]["wifi_polling"];
    assert_eq!(rate["window_ms"], 1000);
    assert_eq!(rate["report_hz"], 125.);
    assert_eq!(rate["wake_hz"], 125.);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), lost)?;
    let rejoining = serde_json::to_value(s.snapshot(lost))?;
    let wireless = &rejoining["devices"][0]["wireless"];
    assert!(wireless.get("wifi_polling").is_none());
    assert_eq!(&wireless["recent_disconnects"][0]["wifi_polling"], rate);
    Ok(())
}

#[test]
fn failed_management_replies_leave_the_other_player_and_handshake_intact() -> io::Result<()> {
    use nix::libc::{EAGAIN, EBUSY, EINTR, ENETDOWN, ENOBUFS, ETIMEDOUT};
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let mut probe = packet(SECOND, 0x40, &[]);
    let mut assoc = packet(SECOND, 0, &[0; 14]);
    for errno in [ENOBUFS, EAGAIN, EBUSY, ETIMEDOUT, EINTR] {
        for request in [&mut probe, &mut assoc, &mut packet(FIRST, 0x20, &[0; 14])] {
            s.r.io.error.set(Some(errno));
            s.wifi_packet(request, Instant::now())?;
            assert!(s.r.io.error.get().is_none());
        }
    }
    assert!(s.r.io.frames.borrow().is_empty());
    assert_eq!(s.clients.0.len(), 1);
    assert_eq!(s.r.peers.len(), 1);
    s.wifi_packet(&mut assoc, Instant::now())?;
    s.clients.0.get_mut(&2).unwrap().link = Link::key_installed(1, Instant::now());
    s.r.install_key(2, &[2; 16], 1)?;
    s.r.gip(2, SECOND, false, &crate::session::security_complete(0, 1))?;
    let mut confirm = packet(SECOND, 0x70, &wire::ENCRYPT_CONFIRM);
    s.r.io.error.set(Some(ETIMEDOUT));
    s.wifi_packet(&mut confirm, Instant::now())?;
    assert!(matches!(s.clients.0[&2].link, Link::KeyInstalled { .. }));
    assert_eq!(s.r.peers[&2].pending.borrow().len(), 1);
    s.wifi_packet(&mut confirm, Instant::now())?;
    assert!(s.clients.0[&2].link == Link::Encrypted);
    assert!(s.r.peers[&2].pending.borrow().is_empty());
    s.r.io.error.set(Some(EAGAIN));
    s.r.disassociate(SECOND)?;
    s.remove(2, "test")?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    s.r.io.error.set(Some(ENETDOWN));
    assert_eq!(
        s.wifi_packet(&mut assoc, Instant::now())
            .unwrap_err()
            .raw_os_error(),
        Some(ENETDOWN)
    );
    Ok(())
}

#[test]
fn rejected_submissions_do_not_consume_pairing_attempts() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
    s.start_pairing(Instant::now())?;
    let mut request = packet(FIRST, 0x70, &[0x70, 1]);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut request, Instant::now())?;
    assert!(s.pair.accepts(Instant::now()));
    assert!(!s.bonds.invited(FIRST, Instant::now()));
    assert_eq!(s.r.delivery.sent, 0);
    s.wifi_packet(&mut request, Instant::now())?;
    let until = s.pair.until;
    s.r.io.error.set(Some(nix::libc::EAGAIN));
    s.wifi_packet(&mut request, Instant::now())?;
    assert_eq!(s.r.delivery.sent, 1);
    s.wifi_packet(&mut request, Instant::now())?;
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.pair.until, until);
    Ok(())
}

#[test]
fn pending_rumble_uses_the_latest_levels_and_never_replays_an_expired_pulse() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let play = |endpoint, seq| gip::packet(9, endpoint, seq, &[0, 15, 0, 0, 60, 30, 20, 0, 0]);
    let stop = gip::packet(9, 0, 7, &crate::gamepad::stop_rumble());
    let other = play(1, 1);
    let system = gip::packet(5, SYSTEM, 3, &[1]);
    s.r.gip(1, FIRST, true, &play(0, 1))?;
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    poll(&mut s, FIRST)?;
    s.r.gip(1, FIRST, true, &other)?;
    s.r.gip(1, FIRST, true, &system)?;
    for seq in 1..=MAX_PENDING + 1 {
        s.r.gip(1, FIRST, true, &play(0, seq as u8))?;
    }
    s.r.gip(1, FIRST, true, &stop)?;
    assert!(s.r.peers[&1].tx_failure.get().is_none());
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
    let now = Instant::now();
    let later = now + Duration::from_secs(1);
    for (time, expected) in [(now, other), (now, system), (later, stop)] {
        s.r.peers
            .get_mut(&1)
            .unwrap()
            .respond(&s.r.io, time, false, false)?;
        let mut sent = s.r.io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(
            ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
            expected
        );
    }
    s.r.gip(1, FIRST, true, &play(gip::ACME, 8))?;
    s.r.peers
        .get_mut(&1)
        .unwrap()
        .respond(&s.r.io, later, false, false)?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert!(s.r.io.frames.borrow().iter().all(|frame| frame[0] == 0xc8));
    Ok(())
}

#[test]
fn sequenced_motors_commit_only_successful_writes_including_stereo_pairs() -> io::Result<()> {
    use crate::session::{Endpoint, Route};
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    let io = &s.r.io;
    io.frames.borrow_mut().clear();
    let peer = s.r.peers.get_mut(&1).unwrap();
    let blob = metadata::class_example(
        "Windows.Xbox.Input.Gamepad",
        &[],
        &[],
        &[(32, 14, 16), (9, 9, 0x0e)],
    );
    let mut ep = Endpoint {
        messages: metadata::parse(&blob, (1, 2), (1, 0)).unwrap().1,
        ..Default::default()
    };
    let motor = |peer: &peer::Peer, ep: &mut Endpoint, level: u8| {
        let route = Route {
            id: 1,
            index: 0,
            transmit: &|data, delivery| peer.enqueue(AP, true, data, delivery, now),
        };
        ep.send(
            &route,
            9,
            0,
            &[0, 15, 0, 0, level, 0, u8::from(level != 0), 0, 0],
        )
    };
    let check = |seq, level| -> io::Result<()> {
        let mut frame = io.frames.borrow_mut().pop().unwrap();
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        let (_, data) = ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap();
        assert_eq!(
            data.last_chunk::<13>().unwrap(),
            &[
                9,
                gip::ACME,
                seq,
                9,
                0,
                15,
                0,
                0,
                level,
                0,
                u8::from(level != 0),
                0,
                0
            ]
        );
        Ok(())
    };

    motor(peer, &mut ep, 10)?;
    peer.respond(io, now, false, false)?;
    check(1, 10)?;
    motor(peer, &mut ep, 20)?;
    io.error.set(Some(nix::libc::ENOBUFS));
    peer.respond(io, now, false, false)?;
    for level in 21..=40 {
        motor(peer, &mut ep, level)?;
    }
    peer.respond(io, now, false, false)?;
    check(2, 40)?;
    motor(peer, &mut ep, 50)?;
    peer.respond(io, now + Duration::from_secs(1), false, false)?;
    assert!(peer.pending.borrow().is_empty());

    let stereo = gip::packet(0x60, SYSTEM | 1, 1, &[0; 1536]);
    peer.queue_at(AP, true, &stereo, now)?;
    motor(peer, &mut ep, 60)?;
    motor(peer, &mut ep, 61)?;
    peer.respond(io, now, false, false)?;
    check(3, 61)?;
    assert_eq!(peer.audio.get().with_rumble, 1);
    motor(peer, &mut ep, 0)?;
    peer.respond(io, now, false, false)?;
    check(4, 0)?;
    ep.motor_sequence
        .as_ref()
        .unwrap()
        .store(255, std::sync::atomic::Ordering::Relaxed);
    motor(peer, &mut ep, 0)?;
    peer.respond(io, now, false, false)?;
    check(1, 0)?;
    Ok(())
}

#[test]
fn extended_response_budget_begins_at_the_successful_wake() -> io::Result<()> {
    use nix::{fcntl::OFlag, unistd::pipe2};
    use std::{fs::File, io::Read};
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let peer = s.r.peers.get_mut(&1).unwrap();
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    ep.extended.advertised = true;
    ep.extended.capabilities = Some([0x11; 32]);
    let (r, w) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
    let at = Instant::now();
    let route = crate::session::Route {
        id: 1,
        index: 0,
        transmit: &|data, delivery| peer.enqueue(AP, true, data, delivery, at),
    };
    ep.control_request(&route, File::from(w), "serial", at);
    assert!(!ep.extended.awaiting_response());
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    peer.respond(&s.r.io, at + Duration::from_millis(50), false, false)?;
    assert!(!ep.extended.awaiting_response());
    peer.respond(&s.r.io, at + Duration::from_millis(200), false, false)?;
    ep.extended
        .expire(at + Duration::from_millis(350), &mut ep.rx);
    assert!(ep.extended.awaiting_response());
    ep.extended
        .expire(at + Duration::from_millis(500), &mut ep.rx);
    assert!(!ep.extended.awaiting_response());
    let mut reply = String::new();
    File::from(r).read_to_string(&mut reply)?;
    assert!(reply.contains("timed out"));
    Ok(())
}

#[test]
fn sleeping_peer_discards_expired_queries_but_keeps_setup_commands() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let peer = s.r.peers.get_mut(&1).unwrap();
    let now = Instant::now();
    for command in [0, 1, 4] {
        peer.enqueue(
            AP,
            true,
            &[gip::EXTENDED, SYSTEM, 1, 1, command],
            gip::Delivery::Query {
                expires: now + gip::EXTENDED_TIMEOUT,
                sent: Default::default(),
            },
            now,
        )?;
    }
    let setup = [gip::EXTENDED, SYSTEM | gip::ACME, 2, 1, 0];
    peer.queue_at(AP, true, &setup, now)?;
    peer.respond(&s.r.io, now + gip::EXTENDED_TIMEOUT, false, false)?;
    assert!(peer.pending.borrow().is_empty());
    let mut sent = s.r.io.frames.borrow_mut().pop().unwrap();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    assert_eq!(
        ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
        setup
    );
    Ok(())
}

#[test]
fn stale_headset_audio_never_retires_the_gamepad() -> io::Result<()> {
    use crate::audio::{Action, Audio, INTERVAL};

    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    s.r.io.frames.borrow_mut().clear();
    let mut speaker = Audio::new(&[0, 5], (0, 0), now).unwrap();
    speaker.tick(now)?;
    speaker.control(&[2, 0, 5], now);
    let (read, _writer) = crate::audio::audio_pipe()?;
    speaker.attach_test_pipes(None, Some(read), now);
    speaker.capture(&254u16.to_le_bytes(), now);

    // Miss enough wake windows to overflow an ordinary command queue.
    for i in 0..=MAX_PENDING {
        let t = now + INTERVAL * i as u32;
        let Some(Action::Render(pcm)) = speaker.tick(t)? else {
            panic!("missing render period {i}");
        };
        s.r.gip(
            1,
            FIRST,
            true,
            &gip::packet(0x60, SYSTEM | 1, (i + 1) as u8, &pcm),
        )?;
    }
    let resume = Instant::now() + INTERVAL * (MAX_PENDING as u32 + 1);
    s.expire_wifi(resume)?;
    assert!(s.clients.0.contains_key(&1));
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), resume)?;
    s.expire_wifi(resume)?;
    let status = s.clients.0[&1].wireless(resume);
    assert_eq!(status.input_reports, 2);
    assert_eq!(status.dropped_audio_periods, Some(MAX_PENDING as u64 + 1));
    let delivery = status.audio_delivery.unwrap();
    assert_eq!(delivery.superseded, MAX_PENDING as u64 - 1);
    assert_eq!(delivery.expired, 2);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert!(s.r.io.frames.borrow().iter().all(|frame| frame[0] == 0xc8));
    Ok(())
}

#[test]
fn headset_hotplug_keeps_the_encrypted_gamepad_and_input_live() -> io::Result<()> {
    let headset = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, 16], &[]);
    let original = (0x02d1, 1, 0, 14, metadata::SAMPLE.to_vec());
    for (product, major, minor, size, descriptor) in [original].into_iter().chain(v2_gamepads()) {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let identity = hello(0, 0x045e, product, [major, minor, 0, 0]);
        let identify = gip::packet(4, SYSTEM, 2, &descriptor);
        let (version, reply) = if product == 0x02d1 {
            (1, identify.clone())
        } else {
            (2, capabilities_reply())
        };
        begin_discovery_for(&mut s, 1, FIRST, 1, version, &identity, &identify)?;
        drain(&mut s, 1)?;
        let mut pn = 0;
        let mut deliver = |s: &mut Session<Wifi<Recording>>, data: &[u8]| -> io::Result<()> {
            pn += 1;
            s.wifi_packet(&mut encrypted(FIRST, 1, pn, data), Instant::now())?;
            drain(s, 1)
        };
        let input = |seq| gip::packet(0x20, 0, seq, &vec![0; usize::from(size)]);
        deliver(&mut s, &reply)?;
        deliver(&mut s, &input(1))?;
        s.expire_wifi(Instant::now())?;
        assert!(s.clients.0[&1].input_ready());
        let associated = s.clients.0[&1].associated;
        deliver(&mut s, &hello(1, 0x045e, 0x02f6, [1, 0, 0, 0]))?;
        let client = s.clients.0.get_mut(&1).unwrap();
        client.endpoints.get_mut(&1).unwrap().record_input = true;
        deliver(&mut s, &gip::packet(4, SYSTEM | 1, 2, &headset))?;
        assert!(s.clients.0[&1].endpoints[&1].audio.is_some());
        // The same playback and motor messages share a wake on either
        // generation, independently of how the primary was authenticated.
        let stereo = gip::packet(0x60, SYSTEM | 1, 1, &[0; 1536]);
        let motor = gip::packet(9, 0, 2, &crate::gamepad::stop_rumble());
        s.r.gip(1, FIRST, true, &stereo)?;
        s.r.gip(1, FIRST, true, &motor)?;
        deliver(&mut s, &input(2))?;
        assert_eq!(s.r.peers[&1].audio.get().with_rumble, 1);
        deliver(&mut s, &gip::packet(3, SYSTEM | 1, 3, &[0]))?;
        deliver(&mut s, &input(3))?;
        let client = &s.clients.0[&1];
        assert!(client.input_ready());
        assert!(client.endpoints[&1].audio.is_none());
        assert_eq!(client.wireless(Instant::now()).input_reports, 3);
        assert_eq!(client.associated, associated);
    }
    Ok(())
}

#[test]
fn oversized_headset_audio_keeps_input_and_smaller_commands_live() -> io::Result<()> {
    use nix::libc::EMSGSIZE;
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let stereo = gip::packet(0x60, SYSTEM | 1, 1, &[0; 1536]);
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    let now = Instant::now();
    s.r.gip(1, FIRST, true, &stereo)?;
    s.r.io.error.set(Some(EMSGSIZE));
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), now)?;
    assert!(s.r.io.frames.borrow().is_empty());
    assert!(s.r.peers[&1].pending.borrow().is_empty());

    // Another oversized period must not consume the next control window.
    let control = gip::packet(5, SYSTEM, 8, &[0]);
    let mono = gip::packet(0x60, SYSTEM | 2, 1, &[0; 384]);
    for data in [&stereo, &control, &mono] {
        s.r.gip(1, FIRST, true, data)?;
    }
    for expected in [&control, &mono] {
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        let mut sent = s.r.io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(
            ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
            expected
        );
    }
    s.expire_wifi(now)?;
    assert!(s.clients.0[&1].connected());
    assert_eq!(s.clients.0[&1].wireless(now).input_reports, 2);
    assert_eq!(s.r.peers[&1].audio.get().dropped(), 2);
    assert_eq!(s.r.peers[&1].audio.get().oversized, 2);

    s.r.gip(1, FIRST, true, &control)?;
    s.r.io.error.set(Some(EMSGSIZE));
    assert_eq!(
        poll(&mut s, FIRST).unwrap_err().raw_os_error(),
        Some(EMSGSIZE)
    );
    Ok(())
}

#[test]
fn audio_can_reach_a_slightly_late_wake_before_the_next_render() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let audio = gip::packet(0x60, SYSTEM | 1, 1, &[1; 256]);
    let start = Instant::now();
    s.r.gip(1, FIRST, true, &audio)?;
    // The main loop dispatches input before ticking the renderer.
    let wake = start + crate::audio::INTERVAL + Duration::from_micros(100);
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), wake)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0][0], 0x88);
    assert_eq!(s.r.peers[&1].audio.get().dropped(), 0);
    Ok(())
}

#[test]
fn stereo_survives_a_late_wake_without_holding_up_controls() -> io::Result<()> {
    let io = Recording::default();
    let mut peer = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    peer.key = Some(ccmp::Key::new(&[1; 16], 1)?);
    peer.setup = false;
    let audio = |seq| gip::packet(0x60, SYSTEM | 1, seq, &[seq; 1536]);
    let stop = gip::packet(9, 0, 7, &crate::gamepad::stop_rumble());
    let now = Instant::now();
    let receive = |peer: &mut Peer, expected: &[u8]| -> io::Result<()> {
        peer.respond(&io, now, false, false)?;
        let mut sent = io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(
            ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
            expected
        );
        Ok(())
    };

    // A wake just after the second render can still deliver both periods.
    peer.queue(AP, true, &audio(1))?;
    peer.queue(AP, true, &audio(2))?;
    receive(&mut peer, &audio(1))?;
    receive(&mut peer, &audio(2))?;
    assert_eq!(peer.audio.get().dropped(), 0);

    // A 16 ms gap can put the third render just ahead of the next wake.
    // A stop shares that first wake, even if it was queued last.
    for seq in 3..=5 {
        peer.queue(AP, true, &audio(seq))?;
    }
    assert_eq!(peer.pending.borrow().len(), 3);
    peer.queue(AP, true, &stop)?;
    receive(&mut peer, &[audio(3), stop.clone()].concat())?;
    receive(&mut peer, &audio(4))?;
    receive(&mut peer, &audio(5))?;
    assert_eq!(peer.audio.get().dropped(), 0);

    // The fourth period replaces the oldest. A pending motor command
    // doesn't consume a period.
    for seq in 6..=9 {
        if seq == 7 {
            peer.queue(AP, true, &stop)?;
        }
        peer.queue(AP, true, &audio(seq))?;
    }
    receive(&mut peer, &[audio(7), stop].concat())?;
    receive(&mut peer, &audio(8))?;
    receive(&mut peer, &audio(9))?;
    assert_eq!(peer.audio.get().dropped(), 1);
    let ack = gip::packet(1, SYSTEM, 4, &[0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]);
    for seq in 10..=12 {
        peer.queue(AP, true, &audio(seq))?;
    }
    peer.queue(AP, true, &ack)?;
    receive(&mut peer, &audio(12))?;
    receive(&mut peer, &ack)?;
    assert_eq!(peer.audio.get().superseded, 3);
    assert!(peer.pending.borrow().is_empty());

    // The extra slot doesn't extend the lifetime of stale audio.
    for seq in 13..=15 {
        peer.queue(AP, true, &audio(seq))?;
    }
    let deadline = Instant::now() + 3 * crate::audio::INTERVAL;
    peer.respond(&io, deadline, false, false)?;
    assert_eq!(peer.audio.get().expired, 3);
    assert!(peer.pending.borrow().is_empty());
    assert!(io.frames.borrow().iter().all(|frame| frame[0] == 0xc8));
    Ok(())
}

#[test]
fn stereo_rumble_and_mic_share_each_wake_while_gamepad_input_continues() -> io::Result<()> {
    use crate::audio::{Action, Audio};
    use std::io::{Read, Write};

    for delivery in [
        ControllerDelivery::HostManaged,
        ControllerDelivery::DriverUapsd,
    ] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        let now = Instant::now();
        s.expire_wifi(now)?;
        s.r.peers.get_mut(&1).unwrap().delivery = delivery;
        s.r.io.frames.borrow_mut().clear();

        let mut audio = Audio::new(&[9, 16], (0x045e, 0x02f6), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 9, 16], now);
        let (mut mic, capture) = crate::audio::Microphone::open(now)?;
        let (playback, mut speakers) = crate::audio::audio_pipe()?;
        audio.attach_test_pipes(Some(capture), Some(playback), now);
        let key = ccmp::Key::new(&[1; 16], 1)?;
        let mut previous = 0;
        // One wake per period, including clock corrections and sequence wrap.
        for i in 0..1000u64 {
            let seq = (i % 255 + 1) as u8;
            let frames = [384, 385, 383][i as usize % 3];
            let stereo = [seq, 1, !seq, 2].repeat(frames);
            speakers.write_all(&stereo)?;
            let samples = [seq, !seq].repeat(190 + i as usize % 3);
            let mut capture = (stereo.len() as u16).to_le_bytes().to_vec();
            capture.extend(&samples);
            let at = now + crate::audio::INTERVAL * i as u32;
            audio.capture(&capture, at);
            let mut received = [0; 384];
            let n = mic.read(&mut received)?;
            assert_eq!(&received[..n], samples);
            let Some(Action::Render(pcm)) = audio.tick(at)? else {
                panic!("no stereo period")
            };
            let render = gip::packet(0x60, SYSTEM | 1, seq, &pcm);
            let motor = gip::packet(9, 0, seq, &[0, 15, 0, 0, 40, 20, 5, 0, 0]);
            let pair = if i % 2 == 0 {
                [&motor, &render]
            } else {
                [&render, &motor]
            };
            for data in pair {
                s.r.gip(1, FIRST, true, data)?;
            }
            let input = gip::packet(0x20, 0, seq, &[0; 14]);
            s.wifi_packet(&mut encrypted(FIRST, 1, i + 3, &input), Instant::now())?;
            let mut sent = s.r.io.frames.take();
            assert_eq!(sent.len(), 1);
            let (header, body) = sent[0].split_first_chunk_mut::<26>().unwrap();
            let (pn, data) = key.open(header, body).unwrap();
            assert!(pn.value > previous);
            previous = pn.value;
            let (frame, rest) = gip::Frame::decode(data).unwrap();
            assert_eq!(
                (frame.command, frame.flags, frame.sequence),
                (0x60, SYSTEM | 1, seq)
            );
            assert_eq!(frame.payload, stereo);
            assert_eq!(rest, motor);
        }
        s.expire_wifi(Instant::now())?;
        let client = &s.clients.0[&1];
        assert!(client.connected());
        let status = client.wireless(Instant::now());
        assert_eq!(status.input_reports, 1001);
        let stats = status.audio_delivery.unwrap();
        assert_eq!((stats.submitted, stats.with_rumble), (1000, 1000));
        assert_eq!(status.dropped_audio_periods, Some(0));
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn paired_playback_rechecks_motor_expiry_stop_and_tx_refusals() -> io::Result<()> {
    let io = Recording::default();
    let mut peer = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    peer.key = Some(ccmp::Key::new(&[1; 16], 1)?);
    peer.setup = false;
    let audio = gip::packet(0x60, SYSTEM | 2, 1, &[1; 1536]);
    let pulse = gip::packet(9, 0, 2, &[0, 15, 0, 0, 30, 40, 1, 0, 0]);
    let stop = gip::packet(9, 0, 3, &crate::gamepad::stop_rumble());
    let ack = gip::packet(1, SYSTEM, 4, &[0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]);
    let key = ccmp::Key::new(&[1; 16], 1)?;
    let mut pn = 0;
    let mut receive = |peer: &mut Peer, at, expected: &[u8]| -> io::Result<()> {
        peer.respond(&io, at, false, false)?;
        let mut sent = io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        let (number, data) = key.open(header, body).unwrap();
        assert!(number.value > pn);
        pn = number.value;
        assert_eq!(data, expected);
        Ok(())
    };
    peer.queue(AP, true, &audio)?;
    peer.queue(AP, true, &pulse)?;
    io.error.set(Some(nix::libc::ENOBUFS));
    peer.respond(&io, Instant::now(), false, false)?;
    assert_eq!(peer.pending.borrow().len(), 2);
    peer.queue(AP, true, &stop)?;
    peer.queue(AP, true, &ack)?;
    receive(
        &mut peer,
        Instant::now(),
        &[audio.as_slice(), &stop].concat(),
    )?;
    receive(&mut peer, Instant::now(), &ack)?;

    peer.queue(AP, true, &pulse)?;
    peer.queue(AP, true, &audio)?;
    receive(
        &mut peer,
        Instant::now() + Duration::from_millis(12),
        &audio,
    )?;
    peer.queue(AP, true, &stop)?;
    peer.queue(AP, true, &audio)?;
    io.error.set(Some(nix::libc::EMSGSIZE));
    peer.respond(&io, Instant::now(), false, false)?;
    receive(&mut peer, Instant::now(), &stop)?;
    receive(&mut peer, Instant::now(), &audio)?;
    assert_eq!(peer.audio.get().dropped(), 0);
    assert!(peer.pending.borrow().is_empty());
    Ok(())
}

#[test]
fn idle_audio_stop_clears_only_its_own_periods() -> io::Result<()> {
    let io = Recording::default();
    let mut peer = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    peer.key = Some(ccmp::Key::new(&[1; 16], 1)?);
    peer.setup = false;
    let now = Instant::now();
    let refresh = gip::packet(5, SYSTEM, 1, &[3]);
    let mono = gip::packet(0x60, SYSTEM | 2, 1, &[1; 256]);
    let stereo = gip::packet(0x60, SYSTEM | 1, 1, &[2; 1536]);
    let stop = gip::packet(5, SYSTEM | 1, 2, &[1]);
    for data in [&stereo, &refresh, &mono, &stop] {
        peer.queue_at(AP, true, data, now)?;
    }
    let key = ccmp::Key::new(&[1; 16], 1)?;
    for expected in [[mono, refresh].concat(), stop] {
        peer.respond(&io, now, false, false)?;
        let mut sent = io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(key.open(header, body).unwrap().1, expected);
    }
    assert!(peer.pending.borrow().is_empty());
    assert_eq!(peer.audio.get().superseded, 1);
    assert_eq!(peer.audio.get().with_rumble, 0);
    Ok(())
}

#[test]
fn fresh_audio_replaces_only_its_endpoint_and_yields_to_control() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let peer = s.r.peers.get_mut(&1).unwrap();
    let now = Instant::now();
    let audio = |endpoint, seq| gip::packet(0x60, SYSTEM | endpoint, seq, &[seq; 256]);
    peer.queue(AP, true, &audio(1, 1))?;
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    peer.respond(&s.r.io, now, false, false)?;
    let other = audio(2, 1);
    let stop = gip::packet(9, 0, 7, &crate::gamepad::stop_rumble());
    let latest = audio(1, 2);
    for data in [&other, &stop, &latest] {
        peer.queue(AP, true, data)?;
    }
    for expected in [&other, &stop, &latest] {
        peer.respond(&s.r.io, now, false, false)?;
        let mut sent = s.r.io.frames.borrow_mut().pop().unwrap();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(
            ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
            expected
        );
    }
    assert!(peer.pending.borrow().is_empty());

    // Both copies of Identify must fit, even when the queue is full.
    for seq in 1..=MAX_PENDING - 2 {
        peer.queue(AP, true, &[5, SYSTEM, seq as u8, 1, 0])?;
    }
    peer.queue(AP, true, &other)?;
    peer.queue(AP, true, &latest)?;
    peer.queue(AP, true, &[4, SYSTEM, 1, 0])?;
    peer.queue(AP, true, &latest)?;
    assert_eq!(peer.pending.borrow().len(), MAX_PENDING);
    assert!(peer.tx_failure.get().is_none());
    assert_eq!(peer.audio.get().dropped(), 4);
    assert_eq!(peer.audio.get().queue_full, 3);
    Ok(())
}

#[test]
fn temporary_tx_pressure_does_not_block_input_or_drop_the_command() -> io::Result<()> {
    use nix::libc;
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    s.r.io.error.set(Some(libc::ENOBUFS));
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    let command = gip::packet(5, SYSTEM, 8, &[1]);
    s.r.gip(1, FIRST, true, &command)?;
    s.r.io.error.set(Some(libc::EAGAIN));
    s.wifi_packet(&mut encrypted(FIRST, 1, 4, &input), Instant::now())?;
    for errno in [libc::EBUSY, libc::EINTR] {
        s.r.io.error.set(Some(errno));
        poll(&mut s, FIRST)?;
    }
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 3);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    poll(&mut s, FIRST)?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    let mut sent = s.r.io.frames.borrow()[0].clone();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    assert_eq!(
        ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
        command
    );
    s.r.io.error.set(Some(libc::ENETDOWN));
    assert_eq!(
        poll(&mut s, FIRST).unwrap_err().raw_os_error(),
        Some(libc::ENETDOWN)
    );
    Ok(())
}

#[test]
fn stalled_output_retires_only_that_peer_and_reassociation_starts_empty() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0, &[0; 14]), now)?;
    }
    // Identify retries supersede one another. Fill the queue with distinct
    // commands that cannot be coalesced and check the exact overflow boundary.
    for sequence in 1..=MAX_PENDING {
        s.r.gip(1, FIRST, false, &[5, SYSTEM, sequence as u8, 1, 0])?;
    }
    assert_eq!(s.r.peers[&1].pending.borrow().len(), MAX_PENDING);
    assert!(s.r.peers[&1].tx_failure.get().is_none());
    s.r.gip(1, FIRST, false, &[4, SYSTEM, 1, 0])?;
    assert!(s.r.peers[&1].tx_failure.get().is_some());
    assert!(!s.expire_wifi(now)?);
    assert!(!s.r.peers.contains_key(&1));
    assert_eq!(s.r.peers[&2].mac, SECOND);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(())
}

#[test]
#[ignore = "release-mode CPU timing, excludes radio, kernel and real uinput"]
fn wifi_processing_latency() -> io::Result<()> {
    // Counterbalance order between the two timing modes.
    use recovery::Mode::{Cold, Fixed};
    for mode in [Fixed, Cold, Cold, Fixed] {
        measure_input_processing(mode)?;
    }
    Ok(())
}

fn measure_input_processing(mode: recovery::Mode) -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![36],
        Recording {
            policy: RadioPolicy::CARD,
            ..Recording::default()
        },
    );
    radio.wake_timing = mode;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.expire_wifi(Instant::now())?; // include live polling measurements
    let learning = s.r.peers[&1].learning;
    assert_eq!(learning, mode != recovery::Mode::Fixed);
    let mut received = Instant::now();
    let mut samples = Vec::with_capacity(20_000);
    for pn in 3..=20_002 {
        let mut payload = [0; 14];
        payload[0] = ((pn & 1) as u8) << 4;
        let seq = ((pn - 1) % 255 + 1) as u8;
        let mut packet = encrypted(FIRST, 1, pn, &gip::packet(0x20, 0, seq, &payload));
        received += Duration::from_millis(8);
        let start = Instant::now();
        s.wifi_packet(&mut packet, received)?;
        samples.push(start.elapsed().as_nanos());
        // Real uinput writes consume their events immediately. Bound the
        // simulated sinks outside the sample to avoid timing large copies
        // of earlier packets when their backing vectors grow.
        if pn % 128 == 0 {
            s.clients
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
            s.r.io.frames.borrow_mut().clear();
            s.r.io.rates.borrow_mut().clear();
        }
    }
    assert_eq!(s.clients.0[&1].wireless(received).input_reports, 20_001);
    samples.sort_unstable();
    println!(
        "Protected frame to recorded input, learning {learning}, 20,000 samples, ns: p50 {} p95 {} p99 {} max {}",
        samples[9999], samples[18999], samples[19799], samples[19999]
    );
    Ok(())
}

#[test]
fn refused_empty_reply_is_local_to_one_established_peer() -> io::Result<()> {
    for errno in [nix::libc::EOPNOTSUPP, nix::libc::EINVAL] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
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
        s.r.io.frames.borrow_mut().clear();
        let seq = s.r.peers[&1].sequence.get();
        s.r.io.error.set(Some(errno));
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), start)?;
        assert_eq!(s.r.io.error.get(), None);
        assert_eq!(s.r.peers[&1].sequence.get(), seq);
        for (slot, mac) in [(1, FIRST), (2, SECOND)] {
            let input = gip::packet(0x20, 0, 2, &[0; 14]);
            s.wifi_packet(
                &mut encrypted(mac, slot, 3, &input),
                start + Duration::from_millis(8),
            )?;
            assert_eq!(
                s.clients.0[&slot]
                    .wireless(start + Duration::from_millis(9))
                    .input_reports,
                2
            );
        }
        assert!(s.r.peers[&1].skip_empty);
        assert!(!s.r.peers[&2].skip_empty);
        let due = start + Duration::from_millis(8) + EMPTY_INTERVAL;
        s.r.io.frames.borrow_mut().clear();
        for mac in [FIRST, SECOND] {
            s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), due)?;
        }
        assert_eq!(s.r.io.frames.borrow().len(), 1);
        assert_eq!(&s.r.io.frames.borrow()[0][4..10], &SECOND);
        s.r.gip(1, FIRST, true, &[5, SYSTEM, 3, 1, 0])?;
        s.wifi_packet(
            &mut packet(FIRST, 0x11c8, &[1, 0]),
            due + Duration::from_millis(8),
        )?;
        let frames = s.r.io.frames.borrow();
        assert_eq!(frames.len(), 2);
        assert_eq!(&frames[1][..2], &[0x88, 0x42]);
        assert_eq!(&frames[1][4..10], &FIRST);
        assert_eq!(&frames[1][22..24], &seq.to_le_bytes());
        drop(frames);
        s.r.remove(1)?;
        s.r.associate(1, FIRST)?;
        assert!(!s.r.peers[&1].skip_empty);
    }
    Ok(())
}

#[test]
fn empty_reply_fallback_never_hides_setup_data_or_radio_errors() -> io::Result<()> {
    use nix::libc::{ENODEV, EOPNOTSUPP};
    for (setup, command, error) in [
        (true, false, EOPNOTSUPP),
        (false, true, EOPNOTSUPP),
        (false, false, ENODEV),
    ] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        if setup {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        } else {
            connect(&mut s, 1, FIRST, 1)?;
            s.expire_wifi(Instant::now())?;
        }
        if command {
            s.r.gip(1, FIRST, true, &[5, SYSTEM, 3, 1, 0])?;
        }
        s.r.io.error.set(Some(error));
        assert_eq!(poll(&mut s, FIRST).unwrap_err().raw_os_error(), Some(error));
        assert!(!s.r.peers[&1].skip_empty);
    }
    Ok(())
}

#[test]
fn refused_controller_output_retires_only_its_link() -> io::Result<()> {
    use nix::libc::{EINVAL, ENODEV, EOPNOTSUPP};
    for errno in [EOPNOTSUPP, EINVAL, ENODEV] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 1)?;
        connect(&mut s, 2, SECOND, 2)?;
        s.expire_wifi(Instant::now())?;
        s.r.gip(2, SECOND, true, &[5, SYSTEM, 3, 1, 0])?;
        s.r.io.error.set(Some(errno));
        let result = poll(&mut s, SECOND);
        if errno == ENODEV {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(ENODEV));
            continue;
        }
        result?;
        s.expire_wifi(Instant::now())?;
        assert!(!s.clients.0.contains_key(&2));
        let input = gip::packet(0x20, 0, 2, &[1; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    }
    Ok(())
}

#[test]
fn slow_maintenance_never_queues_checks_or_overrides_a_newer_mute() -> io::Result<()> {
    use crate::session::{Maintenance, worker::Worker};
    use std::sync::mpsc;
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let (started, requests) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let worker = Worker::start("maintenance-test", move |active| {
        started.send(active).unwrap();
        blocked.recv_timeout(Duration::from_secs(2)).unwrap();
        Ok(false)
    })?;
    let mut maintenance = Maintenance { worker };
    let now = Instant::now();
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-mute-{}", crate::hex(&salt)));
    s.bonds = Bonds::load(&dir, AP)?;
    maintenance.update(&mut s, now, None)?;
    requests.recv_timeout(Duration::from_secs(2)).unwrap();
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), now)?;
    assert_eq!(s.clients.0[&1].wireless(now).input_reports, 2);
    // The marker read started before the user disabled rumble.
    let mut reply = Vec::new();
    s.adapter_command("rumble off", now, &mut reply)?;
    assert!(reply.starts_with(b"OK "));
    maintenance.update(&mut s, now, None)?;
    release.send(()).unwrap();
    let end = now + Duration::from_secs(2);
    while maintenance.worker.pending.is_some() {
        maintenance.poll(&mut s.bonds)?;
        assert!(Instant::now() < end);
        std::thread::yield_now();
    }
    assert!(!s.bonds.global_rumble);
    assert!(requests.try_recv().is_err());
    std::fs::remove_dir_all(dir)
}

#[test]
fn a_noack_refusal_keeps_driver_rate_and_retries_only_a_definite_rejection() -> io::Result<()> {
    let io = Recording {
        policy: intel_43f0().card_policy(FULL_TX),
        ..Recording::default()
    };
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup_recovery = true;
    io.error.set(Some(nix::libc::EBUSY));
    p.respond(&io, p.last_seen + Duration::from_millis(8), false, false)?;
    assert_eq!(p.sequence.get(), 0);
    assert!(io.frames.borrow().is_empty());
    io.error.set(Some(nix::libc::EOPNOTSUPP));
    for _ in 0..2 {
        p.respond(&io, p.last_seen + Duration::from_millis(8), false, false)?;
    }
    assert_eq!(io.single_attempt_nulls.get(), 2);
    assert_eq!(io.rates.take(), vec![true; 4]);
    assert_eq!(io.frames.take().len(), 2);
    assert_eq!(p.sequence.get(), 0x20);
    assert!(!p.skip_empty);
    Ok(())
}

#[test]
fn presets_off_restores_only_after_verified_gamepad_input_and_unloads_on_handoff() -> io::Result<()>
{
    use crate::status::{ReplyTiming, TimingMode, Timings};
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy: RadioPolicy::CARD,
            ..Recording::default()
        },
    );
    radio.wake_timing = recovery::Mode::Cold;
    radio.profiles = Some(profiles::Profiles::new(
        Mode::Independent,
        true,
        false,
        vec![],
    ));
    let guard = interface::Guard::default();
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.pair.close();
    connect(&mut s, 1, FIRST, 1)?;
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&guard);
    let link = s.r.peers.get_mut(&1).unwrap();
    assert!(!link.series_default);
    let replies = Timings {
        active: Some(ReplyTiming {
            report_us: 8000,
            interval_us: 8000,
            delay_us: 3700,
        }),
        idle: Some(ReplyTiming {
            report_us: 8000,
            interval_us: 65000,
            delay_us: 61000,
        }),
    };
    link.recovery.restore(replies);
    s.confirm_channel(&guard);
    let saved = guard.timings.lock().unwrap().take().unwrap();
    assert_eq!(
        s.snapshot(Instant::now()).timing_profile.unwrap().replies,
        replies
    );
    s.remove(1, "test reconnect")?;
    s.r.profiles = Some(profiles::Profiles::new(
        Mode::Independent,
        true,
        false,
        saved,
    ));
    s.read_only = true;
    identify(&mut s, 1, FIRST, 2)?;
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&guard);
    assert!(s.r.timing_profile().is_none());
    assert!(!s.r.peers[&1].every_wake());
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 2, 2, &input), Instant::now())?;
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&guard);
    let restored = s.r.timing_profile().unwrap();
    assert_eq!(restored.context.mode, TimingMode::Independent);
    assert_eq!(restored.replies, replies);
    assert!(guard.timings.lock().unwrap().is_none());
    s.r.reset_pairing(false, Some(FIRST))?;
    assert_eq!(
        s.r.profiles
            .as_ref()
            .unwrap()
            .get(FIRST, None, restored.context),
        Some(replies)
    );
    guard.transition(interface::Transition::Shared);
    s.confirm_channel(&guard);
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&guard);
    assert!(s.r.timing_profile().is_none());
    assert!(!s.r.peers[&1].every_wake());
    assert!(s.r.peers[&1].recovery.delay().is_none());
    s.r.forget(FIRST);
    assert!(
        s.r.profiles
            .as_ref()
            .unwrap()
            .get(FIRST, None, restored.context)
            .is_none()
    );
    Ok(())
}

#[test]
fn crowded_playback_leaves_room_for_control_and_never_bursts_on_late_wakes() -> io::Result<()> {
    use crate::audio::INTERVAL;
    for len in [256, 384, 1536] {
        for policy in [RadioPolicy::CARD, mt7922_card().card_policy(FULL_TX)] {
            let io = Recording {
                policy,
                ..Default::default()
            };
            let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
            p.setup = false;
            p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
            let start = Instant::now();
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
            let audio = |seq| gip::packet(0x60, SYSTEM | 1, seq, &vec![seq; len]);
            p.queue_at(AP, true, &audio(1), start)?;
            p.queue_at(AP, true, &audio(2), start + INTERVAL)?;
            p.queue_at(AP, true, &ack, start + INTERVAL)?;
            let t = start + INTERVAL * 2;
            p.respond(&io, t, true, false)?;
            p.queue_at(AP, true, &audio(3), t)?;
            p.respond(&io, t + INTERVAL, true, false)?;
            // Mic bursts as short as 379 us were measured on the MT7922.
            p.queue_at(AP, true, &audio(4), t + INTERVAL)?;
            p.respond(&io, t + INTERVAL + Duration::from_micros(379), true, false)?;
            assert_eq!(io.frames.borrow().len(), 2);
            // Preserve the measured p10 spacing (3120 us), even with
            // a second controller and a recent microphone burst.
            p.respond(&io, t + INTERVAL + Duration::from_micros(3120), true, false)?;
            let mut frames = io.frames.take();
            assert_eq!(frames.len(), 3);
            let key = ccmp::Key::new(&[9; 16], 1)?;
            let mut last = 0;
            for (packet, expected) in frames.iter_mut().zip([ack.to_vec(), audio(3), audio(4)]) {
                let (h, b) = packet.split_first_chunk_mut::<26>().unwrap();
                let (pn, body) = key.open(h, b).unwrap();
                assert!(pn.value > last);
                last = pn.value;
                assert_eq!(body, expected);
            }
            assert_eq!(p.audio.get().submitted, 2);
            assert_eq!(p.audio.get().superseded, 2);
        }
    }
    Ok(())
}

#[test]
fn during_stereo_only_optional_setup_polls_are_spaced() -> io::Result<()> {
    use crate::audio::INTERVAL;
    let mut io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        fast_playback: true,
        ..Default::default()
    };
    let mut p = Peer::new(AP, SECOND, ControllerDelivery::HostManaged);
    let now = Instant::now();
    p.respond(&io, now, true, false)?;
    p.respond(&io, now + INTERVAL, true, false)?;
    assert_eq!(io.frames.take().len(), 1);
    p.queue(AP, false, &gip::packet(4, SYSTEM, 7, &[]))?;
    p.respond(&io, now + INTERVAL * 2, true, false)?;
    assert_eq!(io.frames.take()[0][0], 0x88);
    p.respond(&io, now + INTERVAL * 3, true, false)?;
    io.fast_playback = false;
    p.respond(&io, now + INTERVAL * 4, true, false)?;
    assert_eq!(io.frames.take().len(), 2);
    Ok(())
}

#[test]
fn fast_stereo_keeps_three_fresh_periods_and_retries_during_a_join() -> io::Result<()> {
    use crate::audio::INTERVAL;
    let io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        fast_playback: true,
        ..Default::default()
    };
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup = false;
    p.setup_contention = true;
    p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
    let start = Instant::now();
    let pcm = |seq| gip::packet(0x60, SYSTEM | 1, seq, &[seq; 1536]);
    for n in 0..3 {
        p.queue_at(AP, true, &pcm(n + 1), start + INTERVAL * u32::from(n))?;
    }
    // Two missed microphone wakes followed by three fresh opportunities.
    // At an 8 ms cadence all three periods still have 8 ms to spare.
    for n in 2..5 {
        p.respond(&io, start + INTERVAL * n, true, false)?;
    }
    let key = ccmp::Key::new(&[9; 16], 1)?;
    assert_eq!(io.playback_attempts.take(), [false; 3]);
    for (seq, packet) in (1..=3).zip(io.frames.take().iter_mut()) {
        let (h, b) = packet.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(key.open(h, b).unwrap().1, pcm(seq));
    }
    assert_eq!(p.audio.get().submitted, 3);
    assert_eq!(p.audio.get().superseded, 0);
    p.queue_at(AP, true, &pcm(4), start + INTERVAL * 5)?;
    p.respond(&io, start + INTERVAL * 8, true, false)?;
    assert_eq!(p.audio.get().expired, 1);
    assert!(io.playback_attempts.take().is_empty());
    Ok(())
}

#[test]
fn stereo_feedback_is_link_specific_single_use_and_never_a_controller_wake() -> io::Result<()> {
    use crate::audio::INTERVAL;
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
    s.r.io.policy = mt7922_card().card_policy(FULL_TX);
    s.r.io.fast_playback = true;
    s.r.io.frames.take();
    let pcm = |seq| gip::packet(0x60, SYSTEM | 1, seq, &[seq; 1536]);
    let service = |s: &mut Session<Wifi<Recording>>, now| {
        s.r.peers
            .get_mut(&1)
            .unwrap()
            .service_stereo(&s.r.io, now, true)
    };
    let p = s.r.peers.get_mut(&1).unwrap();
    p.queue_at(AP, true, &pcm(1), start)?;
    p.respond(&s.r.io, start, true, false)?;
    let feedback = |sent: &[u8]| {
        let mut data = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
        data.extend(sent);
        data
    };
    let mut ack = feedback(&s.r.io.frames.take()[0]);
    let at = start + INTERVAL;
    p.queue_at(AP, true, &pcm(2), at)?;
    for (offset, mask) in [
        (8, 0x08),
        (11, 4),
        (11 + 10, 1),
        (11 + 22, 16),
        (11 + 24, 1),
    ] {
        let mut bad = ack.clone();
        bad[offset] ^= mask;
        s.wifi_packet(&mut bad, at)?;
    }
    let mut other = ack.clone();
    other[15..21].copy_from_slice(&SECOND);
    s.wifi_packet(&mut other, at)?;
    s.wifi_packet(&mut ack[..ack.len() - 1].to_vec(), at)?;
    service(&mut s, at)?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut ack, at)?;
    service(&mut s, at)?;
    let mut sent = s.r.io.frames.take();
    assert_eq!(sent.len(), 1);
    let mut failed = feedback(&sent[0]);
    let (header, body) = sent[0].split_first_chunk_mut::<26>().unwrap();
    assert_eq!(
        ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap().1,
        pcm(2)
    );
    let later = at + INTERVAL;
    s.r.peers[&1].queue_at(AP, true, &pcm(3), later)?;
    s.wifi_packet(&mut ack, later)?;
    failed[8] = 1;
    s.wifi_packet(&mut failed, later)?;
    failed[8] = 0;
    s.wifi_packet(&mut failed, later)?;
    service(&mut s, later)?;
    assert!(s.r.io.frames.borrow().is_empty());
    assert_eq!(s.r.peers[&1].last_seen, start);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    Ok(())
}

#[test]
fn other_pads_cannot_clock_stereo_and_feedback_stops_on_silence() -> io::Result<()> {
    use crate::audio::INTERVAL;
    let mut radio = Wifi::new(AP, vec![149], Recording::default());
    let third = [0x7e, 6, 5, 4, 3, 3];
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND, third]),
    );
    for (slot, mac) in [(1, FIRST), (2, SECOND), (3, third)] {
        connect(&mut s, slot, mac, slot)?;
    }
    let start = Instant::now();
    s.expire_wifi(start)?;
    s.r.io.policy = mt7922_card().card_policy(FULL_TX);
    s.r.io.fast_playback = true;
    s.r.io.frames.take();
    // Simulate a second of regular completions with every other mic
    // wake missing. Then stop all uplink traffic from the speaker.
    for n in 0..137 {
        let at = start + INTERVAL * n;
        let pcm = gip::packet(0x60, SYSTEM | 1, (n + 1) as u8, &[0; 1536]);
        s.r.peers[&1].queue_at(AP, true, &pcm, at)?;
        for mac in [SECOND, third] {
            s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), at)?;
        }
        assert!(
            s.r.io
                .frames
                .take()
                .iter()
                .all(|frame| frame[4..10] != FIRST)
        );
        if n <= 124 && n % 2 == 0 {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
        }
        s.r.peers
            .get_mut(&1)
            .unwrap()
            .service_stereo(&s.r.io, at, true)?;
        let frames = s.r.io.frames.take();
        if n >= 133 {
            assert!(frames.is_empty());
            continue;
        }
        assert_eq!(frames.len(), 1);
        let mut ack = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
        ack.extend(&frames[0]);
        s.wifi_packet(&mut ack, at + Duration::from_micros(5750))?;
    }
    assert_eq!(s.r.peers[&1].last_seen, start + INTERVAL * 124);
    assert_eq!(s.r.peers[&1].audio.get().submitted, 133);
    for slot in [2, 3] {
        assert_eq!(s.r.peers[&slot].last_seen, start + INTERVAL * 136);
    }
    Ok(())
}

#[test]
fn delayed_stereo_completion_drains_the_reserve_in_order() -> io::Result<()> {
    let io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        fast_playback: true,
        ..Default::default()
    };
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup = false;
    p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let pcm = |seq| gip::packet(0x60, SYSTEM | 1, seq, &[seq; 1536]);
    let ack = |p: &mut Peer, i: usize, ms| {
        let frames = io.frames.borrow();
        let frame = &frames[i];
        p.playback_status(
            u16::from_le_bytes([frame[22], frame[23]]),
            frame.len(),
            true,
            at(ms),
        );
    };
    p.queue_at(AP, true, &pcm(1), start)?;
    p.respond(&io, start, true, false)?;
    ack(&mut p, 0, 6);
    p.queue_at(AP, true, &pcm(2), at(8))?;
    p.respond(&io, at(8), true, false)?;
    // The card takes 36 ms to report the second transmission. The next
    // four periods arrive without a microphone packet or any TX status.
    for n in 2..=5u8 {
        let now = at(8 * u64::from(n));
        p.queue_at(AP, true, &pcm(n + 1), now)?;
        p.service_stereo(&io, now, true)?;
    }
    assert_eq!(io.frames.borrow().len(), 2);
    assert_eq!(p.pending.borrow().len(), 4);
    for (i, ms) in [44, 50, 56, 62].into_iter().enumerate() {
        ack(&mut p, i + 1, ms);
        p.service_stereo(&io, at(ms), true)?;
    }
    p.service_stereo(&io, at(64), true)?;
    assert_eq!(p.last_seen, at(8));
    assert_eq!(p.audio.get().dropped(), 0);
    assert_eq!(p.audio.get().submitted, 6);
    let key = ccmp::Key::new(&[9; 16], 1)?;
    for (seq, packet) in (1..=6).zip(io.frames.take().iter_mut()) {
        let (h, b) = packet.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(key.open(h, b).unwrap().1, pcm(seq));
    }
    Ok(())
}

#[test]
fn missed_stereo_ack_does_not_flush_newer_audio_or_allow_a_send() -> io::Result<()> {
    let io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        fast_playback: true,
        ..Default::default()
    };
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup = false;
    p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let pcm = |seq| gip::packet(0x60, SYSTEM | 1, seq, &[seq; 1536]);
    p.queue_at(AP, true, &pcm(1), start)?;
    let stop = gip::packet(9, 0, 7, &crate::gamepad::stop_rumble());
    p.queue_at(AP, true, &stop, start)?;
    p.respond(&io, start, true, false)?;
    assert_eq!(p.audio.get().with_rumble, 1);
    let ack = |p: &mut Peer, ok, ms| {
        let packet = &io.frames.take()[0];
        let seq = u16::from_le_bytes([packet[22], packet[23]]);
        p.playback_status(seq, packet.len(), ok, at(ms));
    };
    ack(&mut p, true, 6);
    p.queue_at(AP, true, &pcm(2), at(8))?;
    p.respond(&io, at(8), true, false)?;
    for n in 2..=4u8 {
        p.queue_at(AP, true, &pcm(n + 1), at(8 * u64::from(n)))?;
    }
    ack(&mut p, false, 33);
    p.queue_at(AP, true, &pcm(6), at(40))?;
    p.service_stereo(&io, at(40), true)?;
    assert!(io.frames.borrow().is_empty());
    assert_eq!(p.pending.borrow().len(), 4);
    assert_eq!(p.audio.get().dropped(), 0);
    p.respond(&io, at(41), true, false)?;
    let packet = &mut io.frames.take()[0];
    let (h, b) = packet.split_first_chunk_mut::<26>().unwrap();
    assert_eq!(ccmp::Key::new(&[9; 16], 1)?.open(h, b).unwrap().1, pcm(3));
    // No further feedback. The three remaining periods expire even
    // if the next genuine wake arrives right at the last deadline.
    p.respond(&io, at(136), true, false)?;
    assert_eq!(p.audio.get().expired, 3);
    assert_eq!(p.audio.get().submitted, 3);
    Ok(())
}

#[test]
fn overflowing_stereo_reserve_softens_the_cut_and_keeps_the_skip_count() -> io::Result<()> {
    let io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        fast_playback: true,
        ..Default::default()
    };
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup = false;
    p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let before = [0x00, 0x80, 0xff, 0x7f].repeat(383);
    let after = [0xff, 0x7f, 0x00, 0x80].repeat(385);
    let pcm = |seq, data: &[u8]| gip::packet(0x60, SYSTEM | 1, seq, data);
    p.queue_at(AP, true, &pcm(1, &before), start)?;
    p.respond(&io, start, true, false)?;
    let sent = &io.frames.take()[0];
    p.playback_status(
        u16::from_le_bytes([sent[22], sent[23]]),
        sent.len(),
        true,
        at(7),
    );
    p.queue_at(AP, true, &pcm(2, &before), at(8))?;
    for n in 2..=12u8 {
        p.queue_at(AP, true, &pcm(n + 1, &after), at(8 * u64::from(n)))?;
    }
    assert_eq!(p.audio.get().dropped(), 0);
    p.queue_at(AP, true, &pcm(14, &after), at(102))?;
    assert_eq!(p.audio.get().superseded, 1);
    let key = ccmp::Key::new(&[9; 16], 1)?;
    for (seq, ms) in [(3, 102), (4, 110)] {
        p.respond(&io, at(ms), true, false)?;
        let packet = &mut io.frames.take()[0];
        let (h, b) = packet.split_first_chunk_mut::<26>().unwrap();
        let (_, plain) = key.open(h, b).unwrap();
        let (gip, rest) = gip::Frame::decode(plain).unwrap();
        assert_eq!(gip.sequence, seq);
        assert!(rest.is_empty());
        let bytes = gip.payload;
        if seq == 4 {
            assert_eq!(bytes, after);
            continue;
        }
        assert_eq!(&bytes[..4], &before[..4]);
        assert_eq!(&bytes[95 * 4..], &after[95 * 4..]);
        for channel in [0, 2] {
            let sample =
                |i: usize| i16::from_le_bytes([bytes[i * 4 + channel], bytes[i * 4 + channel + 1]]);
            let peak = (1..=95)
                .map(|i| sample(i).abs_diff(sample(i - 1)))
                .max()
                .unwrap();
            assert!(peak <= 690, "step of {peak} in channel {}", channel / 2);
        }
    }
    assert_eq!(p.audio.get().dropped(), 1);
    Ok(())
}

#[test]
fn only_standalone_playback_can_skip_retries_on_a_contended_card() -> io::Result<()> {
    let io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        ..Default::default()
    };
    let start = Instant::now();
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.setup = false;
    p.key = Some(ccmp::Key::new(&[9; 16], 1)?);
    let pcm = gip::packet(0x60, SYSTEM | 1, 1, &[0; 384]);
    p.setup_contention = true;
    for (n, multiple, split, once) in [
        (0, false, false, false),
        (1, true, true, false),
        (2, true, false, true),
    ] {
        let t = start + crate::audio::INTERVAL * n;
        p.queue_at(AP, true, &pcm, t)?;
        p.respond(&io, t, multiple, split)?;
        assert_eq!(io.playback_attempts.take(), [once]);
    }
    let t = start + crate::audio::INTERVAL * 3;
    let stereo = gip::packet(0x60, SYSTEM | 1, 2, &[0; 1536]);
    p.queue_at(AP, true, &stereo, t)?;
    p.queue_at(
        AP,
        true,
        &gip::packet(9, 0, 3, &crate::gamepad::stop_rumble()),
        t,
    )?;
    p.respond(&io, t, true, false)?;
    assert_eq!(io.playback_attempts.take(), [false]);
    assert_eq!(p.audio.get().with_rumble, 1);
    // A refused attempt only changes this peer's playback, never
    // the direct reply qualification or the radio-wide policy.
    io.error.set(Some(nix::libc::EOPNOTSUPP));
    for n in [4, 5] {
        let t = start + crate::audio::INTERVAL * n;
        p.queue_at(AP, true, &pcm, t)?;
        p.respond(&io, t, true, false)?;
    }
    assert_eq!(io.playback_attempts.take(), [true, false, false]);
    assert!(!p.noack_refused.get());
    assert_eq!(p.audio.get().submitted, 6);
    assert_eq!(io.frames.borrow().len(), 6);
    Ok(())
}

#[test]
fn microphone_jitter_preserves_fresh_audio_in_both_short_wakes() -> io::Result<()> {
    let io = Recording {
        policy: mt7922_card().card_policy(FULL_TX),
        ..Default::default()
    };
    let mut p = Peer::new(AP, FIRST, ControllerDelivery::HostManaged);
    p.key = Some(ccmp::Key::new(&[1; 16], 1)?);
    p.setup = false;
    let start = p.last_seen;
    let us = |n| start + Duration::from_micros(n);
    let period = |n| gip::packet(0x60, SYSTEM | 1, n, &[n; 384]);
    // Late microphone followed by a short interval, within the
    // measured 3.12..24.78 ms range. No retry suppression during play.
    p.queue_at(AP, true, &period(1), us(0))?;
    p.queue_at(AP, true, &period(2), us(8000))?;
    p.respond(&io, us(12880), true, false)?;
    p.respond(&io, us(16000), true, false)?;
    assert_eq!(io.playback_attempts.take(), [false, false]);
    assert_eq!(p.audio.get().dropped(), 0);
    let key = ccmp::Key::new(&[1; 16], 1)?;
    for (n, mut sent) in (1..=2).zip(io.frames.take()) {
        let (h, b) = sent.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(key.open(h, b).unwrap().1, period(n));
    }
    Ok(())
}
