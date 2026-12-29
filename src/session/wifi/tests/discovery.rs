// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

fn start_gamepad(s: &mut Session<Wifi<Recording>>, version: u8, metadata: &[u8]) -> io::Result<()> {
    let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    let identify = gip::packet(4, SYSTEM, 2, metadata);
    begin_discovery_for(s, 1, FIRST, 9, version, &identity, &identify)?;
    drain(s, 1)?;
    let response = if version == 1 {
        identify
    } else {
        capabilities_reply()
    };
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &response), Instant::now())?;
    drain(s, 1)?;
    assert!(s.clients.0[&1].endpoints[&0].start_request.is_some());
    Ok(())
}

#[test]
fn event_status_confirms_both_protected_start_paths_without_reporting_input() -> io::Result<()> {
    for version in [1, 2] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        start_gamepad(&mut s, version, &metadata::series_example((5, 9), true))?;
        let mut status = [0; 35];
        status[..6].copy_from_slice(&[0x8b, 2, 0, 0, 1, 0x42]);
        let mut inconsistent = status;
        inconsistent[4] = 4;
        let mut pn = 1;
        for invalid in [
            gip::packet(3, SYSTEM, 2, &[0x8b, 0]),
            gip::packet(3, SYSTEM, 3, &status[..4]),
            gip::packet(3, SYSTEM, 4, &status[..34]),
            gip::packet(3, SYSTEM, 5, &inconsistent),
            gip::packet(3, SYSTEM | 1, 6, &status),
            // A reassembled status is not a single primary status packet.
            [vec![3, SYSTEM | 0xc0, 7, 35, 35], status.to_vec()].concat(),
            vec![3, SYSTEM | 0x80, 7, 0, 35],
        ] {
            pn += 1;
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, &invalid), Instant::now())?;
            assert!(!s.clients.0[&1].connected());
            assert!(s.clients.0[&1].endpoints[&0].battery.status().is_none());
        }
        // Activity is clear on a resting pad. Full power is sufficient.
        let active = gip::packet(3, SYSTEM | gip::ACME, 8, &status);
        s.wifi_packet(&mut encrypted(FIRST, 9, pn + 1, &active), Instant::now())?;
        drain(&mut s, 1)?;
        let client = &s.clients.0[&1];
        assert!(client.gamepad_ready() && !client.input_ready());
        assert_eq!(client.rx_stats.report_count(), 0);
        assert_eq!(client.endpoints[&0].battery.status().unwrap().percent, 85);

        // Legacy status still updates the battery during play.
        let legacy = gip::packet(3, SYSTEM, 9, &[0x86]);
        s.wifi_packet(&mut encrypted(FIRST, 9, pn + 2, &legacy), Instant::now())?;
        assert_eq!(
            s.clients.0[&1].endpoints[&0]
                .battery
                .status()
                .unwrap()
                .percent,
            50
        );
    }
    Ok(())
}

#[test]
fn legacy_active_confirms_only_an_authenticated_primary_start() -> io::Result<()> {
    for version in [1, 2] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        start_gamepad(
            &mut s,
            version,
            &metadata::gamepad_example((5, 9), 14, false),
        )?;
        let active = gip::packet(3, SYSTEM, 7, &[0x86]);
        for mut invalid in [
            packet(FIRST, 0x1188, &active),
            encrypted(FIRST, 9, 1, &active),
            encrypted(FIRST, 9, 2, &gip::packet(3, SYSTEM | 1, 7, &[0x86])),
            encrypted(FIRST, 9, 3, &[3, 0xe0, 7, 1, 1, 0x86, 3, 0xa0, 7, 0, 1]),
        ] {
            s.wifi_packet(&mut invalid, Instant::now())?;
            assert!(!s.clients.0[&1].gamepad_ready());
        }
        s.wifi_packet(&mut encrypted(FIRST, 9, 4, &active), Instant::now())?;
        let client = &s.clients.0[&1];
        assert!(client.gamepad_ready() && !client.input_ready());
        assert_eq!(client.endpoints[&0].battery.status().unwrap().percent, 50);
    }
    Ok(())
}

#[test]
fn input_must_fit_one_64_byte_message_before_and_after_start() -> io::Result<()> {
    for version in [1, 2] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        start_gamepad(
            &mut s,
            version,
            &metadata::gamepad_example((5, 9), 65, false),
        )?;
        let mut pn = 1;
        for phase in 0..2 {
            for invalid in [
                [
                    vec![32, 0xc0, 2, 14, 14],
                    vec![0; 14],
                    vec![32, 0x80, 2, 0, 14],
                ]
                .concat(),
                gip::packet(32, 0, 3, &[0; 61]),
                [vec![32, 0, 4, 0xbc, 0x80, 0], vec![0; 60]].concat(),
            ] {
                pn += 1;
                s.wifi_packet(&mut encrypted(FIRST, 9, pn, &invalid), Instant::now())?;
                let client = &s.clients.0[&1];
                assert_eq!(client.rx_stats.report_count(), phase);
                assert_eq!(client.gamepad_ready(), phase != 0);
            }
            // The limit is per message, even with another message in this packet.
            let mut valid = gip::packet(32, 0, 5, &[0; 60]);
            valid.extend(gip::packet(7, SYSTEM, 6, &[1, 0x5b]));
            pn += 1;
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, &valid), Instant::now())?;
            assert_eq!(s.clients.0[&1].rx_stats.report_count(), phase + 1);
        }
    }
    Ok(())
}

#[test]
fn early_controls_are_bound_to_one_protected_start() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let blob = metadata::series_example((5, 9), true);
    start_gamepad(&mut s, 2, &blob)?;
    let guide = gip::packet(7, SYSTEM, 1, &[1, 0x5b]);
    for mut invalid in [
        packet(FIRST, 0x1188, &guide),
        encrypted(FIRST, 9, 1, &guide), // already consumed by Get Capabilities
        encrypted(FIRST, 9, 2, &gip::packet(0x0c, 0, 1, &[0; 17])),
        encrypted(FIRST, 9, 3, &gip::packet(0x26, 0, 1, &[0; 18])),
    ] {
        s.wifi_packet(&mut invalid, Instant::now())?;
    }
    assert!(s.clients.0[&1].endpoints[&0].startup_inputs.is_empty());
    for seq in 1..=40 {
        let data = gip::packet(7, SYSTEM, seq, &[seq % 2, 0x5b]);
        let mut frame = encrypted(FIRST, 9, u64::from(seq) + 3, &data);
        s.wifi_packet(&mut frame, Instant::now())?;
    }
    let ep = &s.clients.0[&1].endpoints[&0];
    assert!(ep.starting_gamepad() && ep.pad.is_none());
    assert_eq!(ep.startup_inputs.len(), 32);

    // A power-off status with five events cancels this START. No input
    // from this connection can appear on the next one.
    let mut off = [0; 55];
    off[..5].copy_from_slice(&[0x08, 3, 0, 0, 5]);
    let status = gip::packet(3, SYSTEM, 41, &off);
    s.wifi_packet(&mut encrypted(FIRST, 9, 44, &status), Instant::now())?;
    assert!(!s.clients.0.contains_key(&1));
    start_gamepad(&mut s, 2, &blob)?;
    let active = gip::packet(3, SYSTEM, 2, &[0x80, 0, 0, 0]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &active), Instant::now())?;
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    assert!(ep.pad.as_mut().unwrap().take_events().is_empty());
    Ok(())
}

#[test]
fn variable_input_lengths_work_from_the_first_protected_report() -> io::Result<()> {
    for (blob, min, max) in [
        (metadata::gamepad_example((5, 9), 18, false), 14, 18),
        (metadata::series_example((5, 9), true), 40, 44),
    ] {
        for version in [1, 2] {
            for at_rest in [false, true] {
                let mut radio = Wifi::new(AP, vec![44], Recording::default());
                let mut s =
                    Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
                start_gamepad(&mut s, version, &blob)?;
                if at_rest {
                    let status = gip::packet(3, SYSTEM, 2, &[0x80, 0, 0, 0]);
                    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &status), Instant::now())?;
                }
                for (i, len) in [min, max - 1, max, min + 1].into_iter().enumerate() {
                    let input = gip::packet(0x20, 0, i as u8 + 1, &vec![0; len]);
                    s.wifi_packet(
                        &mut encrypted(FIRST, 9, i as u64 + 3, &input),
                        Instant::now(),
                    )?;
                    let client = &s.clients.0[&1];
                    assert!(client.input_ready());
                    let stats = client.wireless(Instant::now());
                    assert_eq!(stats.input_reports, i as u64 + 1);
                    assert!(stats.input_size_mismatch.is_none());
                }
            }
        }
    }
    Ok(())
}

#[test]
fn extended_gamepad_requires_v2_and_both_command_lists() -> io::Result<()> {
    for (version, missing) in [(1, None), (2, Some(2)), (2, Some(3))] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
        let mut blob = metadata::series_example((5, 9), true);
        if let Some(section) = missing {
            // Replace the last command in just the inbound or outbound list.
            let device = &mut blob[16..];
            let offset = 2 + section * 2;
            let start = usize::from(u16::from_le_bytes([device[offset], device[offset + 1]]));
            let last = start + usize::from(device[start]);
            assert_eq!(device[last], gip::EXTENDED);
            device[last] = 0x60;
        }
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 1, FIRST, 9, version, &identity, &identify)?;
        s.r.io.frames.borrow_mut().clear();
        drain(&mut s, 1)?;
        let frames = s.r.io.frames.take();
        assert_eq!(frames.len(), 3);
        for (mut frame, expected) in frames.into_iter().zip([5, 4, 4]) {
            let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
            let (_, data) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
            assert_eq!(data[0], expected);
            if expected == 5 {
                assert_eq!(&data[3..], &[1, 1]); // Pause
            }
        }
        let input = gip::packet(0x20, 0, 1, &[0; 44]);
        s.wifi_packet(
            &mut encrypted(FIRST, 9, 1, &capabilities_reply()),
            Instant::now(),
        )?;
        s.wifi_packet(&mut encrypted(FIRST, 9, 2, &input), Instant::now())?;
        assert!(s.clients.0[&1].awaiting_discovery());
        assert!(s.clients.0[&1].endpoints[&0].pad.is_none());
        s.wifi_packet(&mut encrypted(FIRST, 9, 3, &identify), Instant::now())?;
        drain(&mut s, 1)?;
        let short = gip::packet(3, SYSTEM, 2, &[0x80, 0]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 4, &short), Instant::now())?;
        assert!(!s.clients.0[&1].connected());
        let status = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 5, &status), Instant::now())?;
        assert!(s.clients.0[&1].gamepad_ready());
        assert!(!s.clients.0[&1].input_ready());
        assert!(s.clients.0[&1].endpoints[&0].start_request.is_none());
        let start = Instant::now();
        for second in 1..=12 {
            let now = start + Duration::from_secs(second);
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
            s.expire_wifi(now)?;
            assert_eq!(s.clients.0[&1].rx_stats.report_count(), 0);
        }
        s.wifi_packet(
            &mut encrypted(FIRST, 9, 6, &input),
            start + Duration::from_secs(13),
        )?;
        assert!(s.clients.0[&1].input_ready());
    }
    Ok(())
}

#[test]
fn extended_gamepad_connects_at_rest_and_acknowledges_idle_requests() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
    begin_discovery_for(&mut s, 1, FIRST, 9, 2, &identity, &identify)?;
    s.r.io.frames.borrow_mut().clear();
    let command = |s: &Session<Wifi<Recording>>| -> io::Result<Vec<u8>> {
        let mut frame = s.r.io.frames.borrow().last().unwrap().clone();
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        Ok(ccmp::Key::new(&[9; 16], 1)?
            .open(header, body)
            .unwrap()
            .1
            .to_vec())
    };
    poll(&mut s, FIRST)?;
    assert!(matches!(&command(&s)?[..], [0x1e, 0x30, _, 1, 0]));
    assert!(s.r.peers[&1].pending.borrow().is_empty());

    let mut caps = capabilities_reply();
    caps[37] = 0x80;
    let expected_map: [u8; 32] = caps[6..].try_into().unwrap();
    let input = gip::packet(0x20, 0, 1, &[0; 44]);
    let mut tampered = encrypted(FIRST, 9, 1, &caps);
    *tampered.last_mut().unwrap() ^= 1;
    s.wifi_packet(&mut tampered, Instant::now())?;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &caps), Instant::now())?;
    let mut pn = 0;
    for wrong in [
        input.clone(),
        identify,
        gip::packet(3, SYSTEM, 1, &[0x80, 0, 0, 0]),
        gip::packet(0x1f, 0x31, 3, &[0]),
        gip::packet(0x1e, 0x31, 1, &caps[4..]),
        gip::packet(0x1e, 0x30, 1, &[0, 2]),
        gip::packet(0x1e, 0x30, 1, &[0; 34]),
        gip::packet(0x1e, 0x30, 1, &caps[4..37]),
        gip::packet(0x1e, 0x30, 1, &[1; 34]),
    ] {
        pn += 1;
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &wrong), Instant::now())?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.pad.is_none() && ep.request.is_some() && ep.start_request.is_none());
        assert_eq!(s.clients.0[&1].endpoints.len(), 1);
    }
    s.wifi_packet(&mut encrypted(FIRST, 9, pn, &caps), Instant::now())?;
    assert!(!s.clients.0[&1].endpoints[&0].starting_gamepad());
    assert!(s.r.peers[&1].pending.borrow().is_empty());

    // The Series idle request has its own ACK, independent of discovery.
    // Even a repeated request cannot finish or reset the outstanding query.
    for _ in 0..2 {
        pn += 1;
        let early = gip::packet(gip::KEEPALIVE, SYSTEM | gip::ACME, 3, &[0]);
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &early), Instant::now())?;
        drain(&mut s, 1)?;
        assert_eq!(
            command(&s)?,
            [1, SYSTEM, 3, 9, 0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]
        );
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.request.is_some() && ep.start_request.is_none() && ep.pad.is_none());
    }

    // A delayed reply cancels an unsent retry. Its ACK uses this very wake.
    let due = Instant::now() - Duration::from_millis(501);
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .request = Some(gip::RequestTimer::new(due));
    s.tick()?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    pn += 1;
    s.wifi_packet(&mut encrypted(FIRST, 9, pn, &caps), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert!(ep.capabilities_error.is_none());
    assert_eq!(ep.extended.capabilities, Some(expected_map));
    assert_eq!(
        command(&s)?,
        [1, SYSTEM, 1, 9, 0, 0x1e, SYSTEM, 34, 0, 0, 0, 0, 0]
    );
    poll(&mut s, FIRST)?;
    assert!(matches!(&command(&s)?[..], [5, SYSTEM, _, 1, 0]));

    let active = gip::packet(3, SYSTEM, 2, &[0x80, 0, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &active), Instant::now())?;
    s.wifi_packet(&mut encrypted(FIRST, 9, pn, &active), Instant::now())?;
    for data in [
        gip::packet(3, SYSTEM, 2, &[0x80, 0]),
        gip::packet(3, SYSTEM, 2, &[0x80, 0, 0, 0, 0]),
        gip::packet(3, SYSTEM | 1, 2, &[0x80, 0, 0, 0]),
        gip::packet(3, SYSTEM, 2, &[0x40, 0, 0, 0]),
        caps,
        gip::packet(0x1f, 0x31, 3, &[0]),
        gip::packet(0x1f, SYSTEM, 4, &[0]),
        gip::packet(0x20, 1, 3, &[0; 44]),
        // 14 bytes of controls, 18 of Share and 8 of DLI are mandatory.
        gip::packet(0x20, 0, 4, &[0; 39]),
        gip::packet(0x20, 0, 5, &[0; 45]),
    ] {
        pn += 1;
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &data), Instant::now())?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.starting_gamepad() && ep.pad.is_none());
        assert!(!s.clients.0[&1].connected());
    }
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    pn += 1;
    let request = gip::packet(gip::KEEPALIVE, SYSTEM | gip::ACME, 10, &[0]);
    s.wifi_packet(&mut encrypted(FIRST, 9, pn, &request), Instant::now())?;
    poll(&mut s, FIRST)?;
    assert_eq!(
        command(&s)?,
        [1, SYSTEM, 10, 9, 0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]
    );
    assert!(!s.clients.0[&1].connected());
    pn += 1;
    s.wifi_packet(&mut encrypted(FIRST, 9, pn, &active), Instant::now())?;
    drain(&mut s, 1)?;
    s.expire_wifi(Instant::now())?;
    assert!(!s.r.peers[&1].setup);
    let ep = &s.clients.0[&1].endpoints[&0];
    assert!(ep.extended.advertised);
    assert_eq!(ep.extended.capabilities, Some(expected_map));
    assert!(s.clients.0[&1].gamepad_ready() && !s.clients.0[&1].input_ready());
    assert_eq!(s.snapshot(Instant::now()).connected, 1);
    assert!(matches!(
        s.paired_devices().next().unwrap().state,
        crate::session::PairedState::Connected(1)
    ));
    assert_eq!(s.controllers(Instant::now()).controllers.len(), 1);
    for data in [
        active,
        gip::packet(0x20, 0, 6, &[0; 39]),
        gip::packet(0x20, 0, 7, &[0; 45]),
    ] {
        pn += 1;
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &data), Instant::now())?;
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        assert!(!s.clients.0[&1].input_ready());
    }
    let mismatch = s.clients.0[&1]
        .wireless(Instant::now())
        .input_size_mismatch
        .unwrap();
    assert_eq!(
        (mismatch.count, mismatch.received, mismatch.advertised),
        (4, 45, 44)
    );
    // In the idle Series capture, a 0x1f request arrived about once
    // per second. Its ACK must not count as input or open a second endpoint.
    for sequence in 1..=12 {
        let request = gip::packet(0x1f, 0x30, sequence, &[0]);
        pn += 1;
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &request), Instant::now())?;
        poll(&mut s, FIRST)?;
        assert_eq!(
            command(&s)?,
            [1, SYSTEM, sequence, 9, 0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]
        );
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &request), Instant::now())?;
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        assert!(s.clients.0[&1].gamepad_ready() && !s.clients.0[&1].input_ready());
        assert_eq!(s.clients.0[&1].endpoints.len(), 1);
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 0);
    }
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    assert!(ep.pad.as_mut().unwrap().take_events().is_empty());
    s.wifi_packet(&mut encrypted(FIRST, 9, pn + 1, &input), Instant::now())?;
    assert!(s.clients.0[&1].input_ready());
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
    Ok(())
}

#[test]
fn cold_timing_requires_fresh_encrypted_input_and_leaves_setup_alone() -> io::Result<()> {
    for (policy, eligible) in [
        (mt7922_card().card_policy(FULL_TX), true),
        (RadioPolicy::REFERENCE, false),
        (RadioPolicy::CARD, true),
        (intel_43f0().card_policy(FULL_TX), true),
        (intel_card().card_policy(FULL_TX), false),
    ] {
        let mut radio = Wifi::new(
            AP,
            vec![161],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        radio.wake_timing = recovery::Mode::Cold;
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
        let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
        begin_discovery_for(&mut s, 1, FIRST, 9, 2, &identity, &identify)?;
        drain(&mut s, 1)?;
        s.wifi_packet(
            &mut encrypted(FIRST, 9, 1, &capabilities_reply()),
            Instant::now(),
        )?;
        drain(&mut s, 1)?;
        let active = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 2, &active), Instant::now())?;
        drain(&mut s, 1)?;
        let mut now = Instant::now();
        s.expire_wifi(now)?;
        assert!(!s.r.peers[&1].series_default);
        assert_eq!(s.r.io.single_attempt_nulls.get(), 0);
        let ms = Duration::from_millis;
        let mut pn = 2;
        let mut seq = 1;
        let mut send = |s: &mut Session<Wifi<Recording>>, at, advance, backlog| -> io::Result<()> {
            pn += 1;
            seq = (seq + advance - 1) % 255 + 1;
            let data = gip::packet(0x20, 0, seq as u8, &[0; 44]);
            let mut frame = packet(FIRST, if backlog { 0x7188 } else { 0x5188 }, &[]);
            let header = frame[8..].try_into().unwrap();
            ccmp::Key::new(&[9; 16], pn)?.seal(&header, &data, &mut frame)?;
            let mut repeat = frame.clone();
            s.wifi_packet(&mut frame, at)?;
            s.wifi_packet(&mut repeat, at + ms(1))?;
            Ok(())
        };
        for _ in 0..12 {
            now += ms(65);
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[0, 0]), now)?;
            s.r.peers
                .get_mut(&1)
                .unwrap()
                .wake_timeout(&s.r.io, now + ms(61), ms(5))?;
        }
        assert_eq!(s.r.io.single_attempt_nulls.get(), 0);
        for step in 0..2 {
            for _ in 0..15 {
                now += ms(8);
                send(&mut s, now, 1, false)?;
            }
            now += ms(216);
            send(&mut s, now, 27, false)?;
            assert_eq!(s.r.peers[&1].every_wake(), eligible && step == 1);
        }
        assert_eq!(s.clients.0[&1].wireless(now).input_reports, 32);
        for _ in 0..3 {
            now += ms(64);
            send(&mut s, now, 8, true)?;
        }
        let before = s.r.io.single_attempt_nulls.get();
        let p = s.r.peers.get_mut(&1).unwrap();
        let early = now + Duration::from_micros(59_750);
        let remaining = p.wake_timeout(&s.r.io, early, ms(5))?;
        assert_eq!(s.r.io.single_attempt_nulls.get(), before);
        assert_eq!(
            remaining,
            if eligible {
                Duration::from_micros(250)
            } else {
                ms(5)
            }
        );
        p.wake_timeout(&s.r.io, early + remaining, ms(5))?;
        assert_eq!(
            s.r.io.single_attempt_nulls.get(),
            before + usize::from(eligible)
        );
        assert_eq!(p.last_seen, now);
        // A change to a split radio cancels a pending timer. Returning
        // to solo operation requires fresh evidence of a mismatch.
        now += ms(65);
        send(&mut s, now, 8, true)?;
        let before = s.r.io.single_attempt_nulls.get();
        s.r.split = true;
        s.expire_wifi(now)?;
        let p = s.r.peers.get_mut(&1).unwrap();
        assert!(!p.every_wake());
        p.wake_timeout(&s.r.io, now + ms(61), ms(5))?;
        assert_eq!(s.r.io.single_attempt_nulls.get(), before);
        s.r.split = false;
        s.expire_wifi(now + ms(62))?;
        assert!(!s.r.peers[&1].every_wake());
        s.expire_wifi(now + ms(2000))?;
        assert!(s.r.peers.is_empty());
        assert_eq!(s.r.setup_retry.contains_key(&FIRST), eligible);
        if let Some(retry) = s.r.setup_retry.get(&FIRST) {
            assert_eq!(retry.channel, 161);
        }
    }
    Ok(())
}

#[test]
fn mt7922_answers_series_wakes_without_changing_other_controllers() -> io::Result<()> {
    for (policy, series) in [
        (mt7922_card().card_policy(FULL_TX), true),
        (RadioPolicy::REFERENCE, false),
    ] {
        let mut radio = Wifi::new(
            AP,
            vec![161],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        radio.shared = true;
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 8)?;
        let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
        let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
        begin_discovery_for(&mut s, 2, SECOND, 9, 2, &identity, &identify)?;
        drain(&mut s, 2)?;
        s.expire_wifi(Instant::now())?;
        // A second player normally causes spacing even during setup.
        let wake = |mac| packet(mac, 0x11c8, &[0, 0]);
        s.r.io.frames.borrow_mut().clear();
        let setup = Instant::now();
        for i in 0..4 {
            s.wifi_packet(&mut wake(SECOND), setup + Duration::from_millis(8 * i))?;
        }
        assert_eq!(s.r.io.frames.take().len(), if series { 4 } else { 1 });
        let start = setup + Duration::from_millis(100);
        s.wifi_packet(&mut encrypted(SECOND, 9, 1, &capabilities_reply()), start)?;
        drain(&mut s, 2)?;
        let active = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
        s.wifi_packet(&mut encrypted(SECOND, 9, 2, &active), start)?;
        drain(&mut s, 2)?;
        s.expire_wifi(start)?;
        assert!(s.clients.0[&2].connected());
        s.r.io.frames.borrow_mut().clear();
        s.r.io.single_attempt_nulls.set(0);
        for i in 0..8 {
            let at = start + Duration::from_millis(100 + 8 * i);
            s.wifi_packet(&mut wake(FIRST), at)?;
            let data = gip::packet(0x20, 0, i as u8 + 1, &[0; 44]);
            s.wifi_packet(&mut encrypted(SECOND, 9, i + 3, &data), at)?;
            s.wifi_packet(&mut encrypted(SECOND, 9, i + 3, &data), at)?;
        }
        let frames = s.r.io.frames.take();
        assert_eq!(frames.iter().filter(|f| f[4..10] == FIRST).count(), 1);
        assert_eq!(
            frames.iter().filter(|f| f[4..10] == SECOND).count(),
            if series { 8 } else { 1 }
        );
        assert_eq!(
            s.r.io.single_attempt_nulls.get(),
            if series { 8 } else { 0 }
        );

        let idle = s.r.peers[&2].last_seen + Duration::from_millis(65);
        s.wifi_packet(&mut queued_request(SECOND, 9, 11, 17)?, idle)?;
        assert_eq!(s.r.peers[&2].pending.borrow().len(), usize::from(!series));
        let mut frames = s.r.io.frames.take();
        assert_eq!(frames.len(), 1);
        if series {
            let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
            let (_, ack) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
            assert_eq!(
                ack,
                [
                    1,
                    SYSTEM,
                    17,
                    9,
                    0,
                    gip::KEEPALIVE,
                    SYSTEM,
                    1,
                    0,
                    0,
                    0,
                    0,
                    0
                ]
            );
        }
        let peer = s.r.peers.get_mut(&2).unwrap();
        peer.wake_timeout(&s.r.io, idle + Duration::from_millis(61), Duration::ZERO)?;
        assert_eq!(s.r.io.frames.take().len(), usize::from(series));
        assert_eq!(peer.last_seen, idle);
        assert_eq!(s.clients.0[&2].wireless(idle).input_reports, 8);
        s.expire_wifi(idle + Duration::from_secs(2))?;
        assert!(!s.r.peers.contains_key(&2));
    }
    Ok(())
}

#[test]
fn extended_gamepad_acknowledges_queued_commands_during_rapid_input() -> io::Result<()> {
    use evdev::{KeyCode, KeyEvent};
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
    begin_discovery_for(&mut s, 1, FIRST, 9, 2, &identity, &identify)?;
    drain(&mut s, 1)?;
    let start = Instant::now();
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &capabilities_reply()), start)?;
    drain(&mut s, 1)?;
    let active = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &active), start)?;
    drain(&mut s, 1)?;
    s.expire_wifi(start)?;
    let mut pn = 2;
    for i in 1..=1500 {
        let now = start + Duration::from_millis(8 * i);
        let mut state = [0; 44];
        // Cycle all buttons and both triggers while moving both sticks.
        let pressed = i % 50 < 25;
        if pressed {
            state[..6].copy_from_slice(&[0xfc, 0xf5, 0xff, 3, 0xff, 3]);
            state[18] = 1; // Share
        }
        let axis = (i as i16).wrapping_mul(971);
        let axes = [axis, !axis, !axis, axis].map(i16::to_le_bytes);
        state[6..14].copy_from_slice(axes.as_flattened());
        let input = gip::packet(0x20, 0, (i % 255 + 1) as u8, &state);
        pn += 1;
        let mut report = encrypted(FIRST, 9, pn, &input);
        if i % 25 == 0 {
            report[8 + 1] |= 0x20; // More Data
            s.r.io.frames.borrow_mut().clear();
        }
        s.wifi_packet(&mut report, now)?;
        if i % 25 == 0 {
            // Release queued commands even inside the 62 ms empty reply interval.
            let replies = s.r.io.frames.take();
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0][0], 0xc8);
            let seq = (i / 25) as u8;
            let guide = gip::packet(7, SYSTEM, seq, &[u8::from(pressed), 0x5b]);
            pn += 1;
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, &guide), now)?;
            let ep = s
                .clients
                .0
                .get_mut(&1)
                .unwrap()
                .endpoints
                .get_mut(&0)
                .unwrap();
            let events = ep.pad.as_mut().unwrap().take_events();
            for key in [
                KeyCode::BTN_MODE,
                KeyCode::KEY_RECORD,
                KeyCode::BTN_THUMBL,
                KeyCode::BTN_THUMBR,
            ] {
                assert!(events.contains(&*KeyEvent::new(key, i32::from(pressed))));
            }
            pn += 1;
            let mut queued = queued_request(FIRST, 9, pn, seq)?;
            s.wifi_packet(&mut queued, now)?;
            assert!(s.r.io.frames.borrow().is_empty());
            s.wifi_packet(
                &mut packet(FIRST, 0x11c8, &[1, 0]),
                now + Duration::from_millis(4),
            )?;
            let mut frames = s.r.io.frames.take();
            assert_eq!(frames.len(), 1);
            let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
            let (_, ack) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
            assert_eq!(ack, [1, SYSTEM, seq, 9, 0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]);
        }
    }
    let now = start + Duration::from_secs(12);
    s.expire_wifi(now)?;
    assert_eq!(s.clients.0[&1].wireless(now).input_reports, 1500);
    assert!(s.clients.0[&1].input_ready());

    // Keep the same link through the measured Series idle cadence. No
    // main reports are due after release, but periodic requests need ACKs.
    let associated = s.clients.0[&1].associated;
    let mut at = now + Duration::from_millis(8);
    pn += 1;
    let release = gip::packet(0x20, 0, 227, &[0; 44]);
    s.wifi_packet(&mut encrypted(FIRST, 9, pn, &release), at)?;
    for wake in 1..=200 {
        at += Duration::from_millis(65);
        if wake % 16 == 0 {
            pn += 1;
            let seq = (wake / 16) as u8;
            s.r.io.frames.take();
            let request = gip::packet(gip::KEEPALIVE, SYSTEM | gip::ACME, seq, &[0]);
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, &request), at)?;
            // The reference receiver can queue the ACK for the next poll.
            if !s.r.peers[&1].pending.borrow().is_empty() {
                at += Duration::from_millis(65);
                s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
            }
            let mut frame = s.r.io.frames.take().pop().unwrap();
            let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
            let (_, ack) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
            assert_eq!(ack, [1, SYSTEM, seq, 9, 0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]);
        } else {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
        }
        s.expire_wifi(at)?;
        assert_eq!(s.clients.0[&1].rx_stats.report_count(), 1501);
    }
    for i in 1..=501 {
        at += Duration::from_millis(8);
        let mut data = [0; 44];
        if i <= 500 {
            data[0] = 0x10;
            data[6..8].copy_from_slice(&(i as i16).wrapping_mul(971).to_le_bytes());
        }
        let input = gip::packet(0x20, 0, ((226 + i) % 255 + 1) as u8, &data);
        pn += 1;
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &input), at)?;
        s.expire_wifi(at)?;
        let client = s.clients.0.get_mut(&1).unwrap();
        assert_eq!(client.associated, associated);
        assert_eq!(client.rx_stats.report_count(), 1501 + i);
        let pad = client.endpoints.get_mut(&0).unwrap().pad.as_mut().unwrap();
        let events = pad.take_events();
        assert!(events.contains(&*KeyEvent::new(KeyCode::BTN_SOUTH, i32::from(i <= 500))));
    }
    Ok(())
}

#[test]
fn protected_capability_errors_are_acknowledged_but_never_start_input() -> io::Result<()> {
    for (status, reason) in [
        (1, "not supported"),
        (2, "not ready"),
        (3, "access denied"),
        (4, "command failed"),
    ] {
        let mut radio = Wifi::new(AP, vec![44], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let hello = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
        let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
        begin_discovery_for(&mut s, 1, FIRST, 9, 2, &hello, &identify)?;
        drain(&mut s, 1)?;
        s.r.io.frames.take();
        // Start at the final deadline. A reply cannot reset or extend it.
        s.clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap()
            .request = Some(expired_request());
        let reply = gip::packet(0x1e, SYSTEM | gip::ACME, 4, &[0, status]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 1, &reply), Instant::now())?;
        drain(&mut s, 1)?;
        let mut frame = s.r.io.frames.take().pop().unwrap();
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        let (_, ack) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
        assert_eq!(ack, [1, SYSTEM, 4, 9, 0, 0x1e, SYSTEM, 2, 0, 0, 0, 0, 0]);
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.pad.is_none() && ep.request.is_some() && ep.start_request.is_none());
        s.tick()?;
        assert!(s.last_disconnect.unwrap().contains(reason));
    }
    Ok(())
}

#[test]
fn extended_gamepad_retries_only_the_query_and_expires_in_isolation() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    // An unlisted VID/PID with an authenticated v2 gamepad contract.
    let identity = hello(0, 0x1234, 0x5678, [3, 1, 0, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::gamepad_example((3, 1), 14, false));
    begin_discovery_for(&mut s, 2, SECOND, 9, 2, &identity, &identify)?;
    s.r.io.frames.borrow_mut().clear();
    for wake in [false, true, true] {
        let due = Instant::now() - Duration::from_millis(501);
        s.clients
            .0
            .get_mut(&2)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap()
            .request = Some(gip::RequestTimer::new(due));
        s.tick()?;
        assert_eq!(s.r.peers[&2].pending.borrow().len(), 1);
        if wake {
            poll(&mut s, SECOND)?;
        }
    }
    let frames = s.r.io.frames.take();
    assert_eq!(frames.len(), 2);
    for mut frame in frames {
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        let (_, data) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
        assert!(matches!(data, [0x1e, 0x30, _, 1, 0]));
    }
    s.clients
        .0
        .get_mut(&2)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .request = Some(expired_request());
    s.tick()?;
    assert!(
        s.last_disconnect
            .as_deref()
            .unwrap()
            .contains("timed out waiting for protected gamepad capabilities")
    );
    assert!(s.clients.0[&1].input_ready() && !s.clients.0.contains_key(&2));
    Ok(())
}

#[test]
fn diagnostic_setup_correlates_management_retries_and_command_writes_with_capture() -> io::Result<()>
{
    use diagnose::SetupCommand;
    let mut radio = Wifi::new(AP, vec![1], Recording::default());
    radio.diagnostic = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let events = diagnose::tests::events(|| {
        begin_protected_discovery(&mut s, 1, FIRST, 3)?;
        miss_then_ack(&mut s, FIRST)?;
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        poll(&mut s, FIRST)?;
        poll(&mut s, FIRST)?;
        poll(&mut s, FIRST)?;
        s.wifi_packet(
            &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
            Instant::now(),
        )?;
        Ok(())
    })?;
    let mut attempts = vec![];
    let mut commands = vec![];
    for event in events {
        match event {
            Evidence::EncryptionReply {
                attempt,
                submitted: true,
            } => attempts.push(attempt),
            Evidence::SetupTx {
                command,
                submitted,
                sequence,
                errno,
            } => commands.push((command, submitted, sequence, errno)),
            _ => (),
        }
    }
    assert_eq!(
        attempts,
        [
            Confirmation::Initial,
            Confirmation::NegativeAckRetry,
            Confirmation::RepeatedRequest
        ]
    );
    let frames = s.r.io.frames.borrow();
    let sequence = |i: usize| u16::from_le_bytes(frames[i][22..24].try_into().unwrap()) >> 4;
    assert_eq!(
        commands,
        [
            (
                SetupCommand::Pause,
                false,
                sequence(1),
                Some(nix::libc::ENOBUFS)
            ),
            (SetupCommand::Pause, true, sequence(1), None),
            (SetupCommand::Identify, true, sequence(2), None),
        ]
    );
    Ok(())
}

#[test]
fn diagnostic_setup_keeps_unmatched_reports_out_of_the_retry_path() -> io::Result<()> {
    for ack in [true, false] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.diagnostic = true;
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        let sent = s.r.io.frames.borrow().len();
        let mut copy = encryption_status(FIRST, ack);
        copy.extend([0; 4]);
        let events = diagnose::tests::events(|| s.wifi_packet(&mut copy, Instant::now()))?;
        assert!(matches!(events.as_slice(), [Evidence::UnmatchedTx { .. }]));
        let peer = &s.r.peers[&1];
        let trace = peer.protected_setup.get().unwrap();
        assert_eq!(trace.first_ack, None);
        assert!(matches!(
            peer.encryption_reply.get(),
            EncryptionReply::AwaitingAck(_)
        ));
        assert_eq!(peer.pending.borrow().len(), 3);
        assert_eq!(s.r.io.frames.borrow().len(), sent);
        s.wifi_packet(&mut encryption_status(FIRST, true), Instant::now())?;
        assert_eq!(
            s.r.peers[&1].protected_setup.get().unwrap().first_ack,
            Some(true)
        );
        assert_eq!(s.r.io.frames.borrow().len(), sent);
    }
    Ok(())
}

#[test]
fn diagnostic_setup_counts_zero_packet_numbers_without_advancing_the_link() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.diagnostic = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    let status = gip::packet(3, SYSTEM, 4, &[0x80, 0, 0, 0]);
    let good = encrypted(FIRST, 9, 1, &status);
    let mut zero = good.clone();
    zero[8 + 26] = 0;
    let events = diagnose::tests::events(|| {
        for _ in 0..6 {
            s.wifi_packet(&mut zero, Instant::now())?;
        }
        assert!(s.clients.0[&1].counters.is_none());
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
        s.wifi_packet(&mut encrypted(FIRST, 8, 1, &status), Instant::now())?;
        s.wifi_packet(&mut good.clone(), Instant::now())?;
        s.wifi_packet(&mut good.clone(), Instant::now())?;
        Ok(())
    })?;
    let trace = s.r.peers[&1].protected_setup.get().unwrap();
    assert_eq!(
        trace.first_rejection,
        Some(ccmp::OpenError::ZeroPacketNumber)
    );
    assert_eq!(
        (
            trace.invalid,
            trace.zero_packet_numbers,
            trace.verification_failures
        ),
        (7, 6, 1)
    );
    assert_eq!((trace.authenticated, trace.fresh), (2, 1));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                Evidence::ProtectedFrame {
                    rejection: Some(_),
                    ..
                }
            ))
            .count(),
        4
    );
    Ok(())
}

fn discovery_radio(policy: RadioPolicy, trial: bool, diagnostic: bool) -> Wifi<Recording> {
    let mut radio = Wifi::new(
        AP,
        vec![1, 36],
        Recording {
            policy,
            ..Recording::default()
        },
    );
    radio.defer_elite_poll = trial;
    radio.diagnostic = diagnostic;
    radio
}

#[test]
fn diagnostic_setup_preserves_elite_protected_discovery_and_input() -> io::Result<()> {
    let hello = hello(0, 0x045e, 0x02e3, [2, 3, 2388, 0]);
    // Synthetic descriptor matching the reported length, not a hardware capture.
    let blob = metadata::example(
        "Windows.Xbox.Input.Gamepad",
        &[0; 149],
        &[],
        &[(0x20, 29, 0x10), (9, 9, 8)],
        (2, 3),
        &[],
    );
    assert_eq!(blob.len(), 286);
    let exercise = |policy, trial, timing, delayed, late_miss: bool| -> io::Result<_> {
        let mut radio = discovery_radio(policy, trial, timing);
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 1, FIRST, 9, 1, &hello, &identify)?;
        let before = s.r.peers[&1].polls;
        let start = Instant::now();
        if late_miss {
            // The original receiver's channel 1 trace had three windows
            // before the observer saw the management reply. Inject a
            // negative slim TX result after spending all three windows.
            s.r.io.frames.take();
            for us in [124, 7995, 16138] {
                s.wifi_packet(
                    &mut packet(FIRST, 0x11c8, &[1, 0]),
                    start + Duration::from_micros(us),
                )?;
            }
            assert!(s.r.peers[&1].pending.borrow().is_empty());
            let mut miss = encryption_status(FIRST, false);
            miss.extend([0; 4]);
            for _ in 0..2 {
                s.wifi_packet(&mut miss, start + Duration::from_millis(26))?;
            }
            assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
            // The two copies of the same status trigger one management
            // retry. Discovery still needs its own controller polls.
            assert_eq!(s.r.io.frames.borrow().len(), 4);
            assert!(s.clients.0[&1].awaiting_discovery());
            assert!(
                !s.clients.0[&1].endpoints[&0]
                    .request
                    .as_ref()
                    .unwrap()
                    .retrying()
            );
        } else {
            s.wifi_packet(&mut encryption_status(FIRST, true), Instant::now())?;
        }
        let mut at = start + Duration::from_millis(if late_miss { 26 } else { 0 });
        let mut tick = || {
            at += Duration::from_millis(8);
            at
        };
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        if delayed {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), tick())?;
            assert_eq!(s.r.io.error.get(), Some(nix::libc::ENOBUFS));
        }
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), tick())?; // Busy, leave Pause queued.
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), tick())?;
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), tick())?;

        // The five protected fragments must each get their ACK in the
        // same wake. The first replaces the queued second Identify.
        let key = ccmp::Key::new(&[9; 16], 1)?;
        if late_miss {
            let frames = s.r.io.frames.borrow();
            // Pause, Identify, backup Identify, management reply, fresh
            // Pause and fresh Identify. The busy write consumed no frame.
            for (i, pn, command) in [(0, 1, 5), (1, 2, 4), (2, 3, 4), (4, 4, 5), (5, 5, 4)] {
                let mut frame = frames[i].clone();
                let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
                let (number, data) = key.open(header, body).unwrap();
                assert_eq!((number.value, data[0]), (pn, command));
                if command == 5 {
                    assert_eq!(&data[3..], &[1, 1]);
                }
            }
        }
        let mut tx = gip::Reliable::start(4, SYSTEM, 5, blob.clone(), Instant::now())?;
        for pn in 1..=5 {
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, tx.packet()), tick())?;
            let mut sent = s.r.io.frames.borrow().last().unwrap().clone();
            let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
            let (_, data) = key.open(header, body).unwrap();
            let ack = tx.acknowledge(data[2], &data[4..], Instant::now());
            assert_eq!(
                ack,
                if pn == 5 {
                    gip::TxAck::CompleteFragment
                } else {
                    gip::TxAck::Send
                }
            );
        }
        let peer = &s.r.peers[&1];
        assert_eq!(peer.protected_setup.get().is_some(), timing);
        if let Some(trace) = peer.protected_setup.get() {
            assert_eq!(trace.first_ack, Some(!late_miss));
            assert_eq!(trace.polls_before, before);
            assert_eq!(trace.deferred_poll, delayed);
            assert_eq!(
                peer.polls - before,
                3 + u32::from(delayed) + 3 * u32::from(late_miss)
            );
            assert_eq!(
                (trace.submitted, trace.identify, trace.metadata_acks),
                if late_miss { (10, 3, 5) } else { (7, 1, 5) }
            );
            assert_eq!((trace.authenticated, trace.fresh), (5, 5));
        }
        s.wifi_packet(&mut encrypted(FIRST, 9, 6, tx.packet()), tick())?;
        let queued = s.r.peers[&1].pending.borrow().len();
        for _ in 0..queued {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), tick())?;
        }
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        let input = gip::packet(0x20, 0, 1, &[0; 29]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 7, &input), tick())?;
        assert!(s.clients.0[&1].input_ready());
        let setups = diagnose::tests::setup_events(|| {
            assert!(!s.expire_wifi(tick())?);
            assert!(!s.expire_wifi(tick())?);
            Ok(())
        })?;
        assert_eq!(setups.len(), usize::from(timing));
        if timing {
            let (connected, stats) = setups[0];
            assert!(connected);
            assert_eq!(stats.deferred_poll, delayed);
            assert_eq!(stats.metadata_acks, 5);
            assert!(stats.fresh >= 5);
        }
        assert!(s.r.peers[&1].protected_setup.get().is_none());
        assert!(s.r.io.changes.borrow().is_empty());
        Ok((s.r.io.frames.take(), s.r.io.rates.take()))
    };
    // The extra poll must leave the sealed frames, ordering, packet
    // numbers, rates and busy-socket recovery identical to the control.
    let original = receiver("02e6").receiver_policy(42, 42)?;
    let slim = receiver("02fe").receiver_policy(42, 42)?;
    let baseline = exercise(original, false, false, false, false)?;
    for timing in [false, true] {
        for policy in [
            original,
            mt7922_card().card_policy(FULL_TX),
            RadioPolicy::CARD,
        ] {
            assert_eq!(exercise(policy, true, timing, false, false)?, baseline);
        }
        assert_eq!(exercise(slim, false, timing, false, false)?, baseline);
        assert_eq!(exercise(slim, true, timing, true, false)?, baseline);
        exercise(slim, false, timing, false, true)?;
    }
    Ok(())
}

fn begin_elite(s: &mut Session<Wifi<Recording>>, key: u8) -> io::Result<()> {
    let identity = hello(0, 0x045e, 0x02e3, [2, 3, 2388, 0]);
    let blob = metadata::gamepad_example((2, 3), 29, false);
    let identify = gip::packet(4, SYSTEM, 2, &blob);
    begin_discovery_for(s, 1, FIRST, key, 1, &identity, &identify)
}

#[test]
fn slim_elite_late_miss_requires_a_submitted_retry_and_an_empty_queue() -> io::Result<()> {
    let slim = receiver("02fe").receiver_policy(42, 42)?;
    let original = receiver("02e6").receiver_policy(42, 42)?;
    for (policy, spent, ack, busy) in [
        (slim, 2, false, false),
        (slim, 3, true, false),
        (slim, 3, false, true),
        (original, 3, false, false),
    ] {
        let mut radio = discovery_radio(policy, false, false);
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_elite(&mut s, 9)?;
        for _ in 0..spent {
            poll(&mut s, FIRST)?;
        }
        s.r.io.error.set(busy.then_some(nix::libc::EBUSY));
        s.wifi_packet(&mut encryption_status(FIRST, ack), Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 3 - spent);
        assert!(s.clients.0[&1].awaiting_discovery());
        assert!(s.clients.0[&1].endpoints[&0].pad.is_none());
    }
    Ok(())
}

#[test]
fn diagnostic_setup_slim_defers_one_elite_window_across_feedback_and_retries() -> io::Result<()> {
    let mut radio = discovery_radio(receiver("02fe").receiver_policy(42, 42)?, true, true);
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_elite(&mut s, 9)?;
    let previous = s.r.peers[&1].sequence.get();
    s.r.io.frames.borrow_mut().clear();
    let now = Instant::now();
    let mut wake = packet(FIRST, 0x11c8, &[1, 0]);
    // Polls 1638 and 1639 bracketed the channel 1 confirmation in the
    // original receiver recording. Model the first queued at dispatch.
    wake[30..32].copy_from_slice(&(1638u16 << 4).to_le_bytes());
    s.wifi_packet(&mut wake, now)?;
    wake[9] |= 8;
    s.wifi_packet(&mut wake, now + Duration::from_micros(200))?;
    let peer = &s.r.peers[&1];
    assert_eq!(peer.last_seen, now);
    assert_eq!(peer.sequence.get(), previous);
    assert_eq!(peer.pending.borrow().len(), 3);
    assert!(s.r.io.frames.borrow().is_empty());
    let mut padded = encryption_status(FIRST, true);
    padded.extend([0; 4]);
    let feedback = now + Duration::from_millis(1);
    let events = diagnose::tests::events(|| {
        s.wifi_packet(&mut padded, feedback)?;
        padded[8] = 1;
        s.wifi_packet(&mut padded, feedback)?;
        s.wifi_packet(&mut padded, feedback)
    })?;
    assert!(matches!(
        events.as_slice(),
        [
            Evidence::UnmatchedTx { .. },
            Evidence::Status {
                reply: ReplyKind::Encryption,
                ack: false,
                netlink: false,
                ..
            },
            Evidence::EncryptionReply {
                attempt: Confirmation::NegativeAckRetry,
                submitted: true
            },
        ]
    ));
    s.wifi_packet(&mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM), feedback)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    // The first copy seen of a new poll can itself carry the Retry bit.
    wake[30..32].copy_from_slice(&(1639u16 << 4).to_le_bytes());
    s.wifi_packet(&mut wake, now + Duration::from_micros(7950))?;
    let peer = &s.r.peers[&1];
    let trace = peer.protected_setup.get().unwrap();
    assert_eq!(trace.first_ack, Some(false));
    assert!(trace.padded_failure && trace.deferred_poll);
    assert_eq!(
        (peer.polls - trace.polls_before, trace.repeated_polls),
        (2, 1)
    );
    assert_eq!((trace.submitted, trace.identify), (1, 0));
    assert_eq!(peer.pending.borrow().len(), 2);
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    Ok(())
}

#[test]
fn diagnostic_setup_slim_silence_expires_and_reconnect_gets_its_own_poll() -> io::Result<()> {
    let mut radio = discovery_radio(receiver("02fe").receiver_policy(42, 42)?, true, true);
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_elite(&mut s, 9)?;
    let now = Instant::now();
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
    // Neither a repeat of the skipped poll nor a rejected protected frame
    // may extend the two-second silence limit.
    let late = now + Duration::from_secs(1);
    s.wifi_packet(&mut packet(FIRST, 0x19c8, &[1, 0]), late)?;
    s.wifi_packet(&mut encrypted(FIRST, 8, 1, &[0; 8]), late)?;
    let setups = diagnose::tests::setup_events(|| {
        s.expire_wifi(now + Duration::from_secs(2))?;
        Ok(())
    })?;
    let [(false, stats)] = setups.as_slice() else {
        panic!("expected a single failed association");
    };
    assert!(stats.deferred_poll);
    assert_eq!(
        (stats.polls, stats.repeated_polls, stats.invalid),
        (1, 1, 1)
    );
    assert_eq!((stats.submitted, stats.queued), (0, 3));
    assert!(
        s.last_disconnect
            .as_deref()
            .unwrap()
            .contains("without an accepted poll or fresh protected data")
    );
    assert!(s.r.peers.is_empty());
    begin_elite(&mut s, 7)?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 2);
    Ok(())
}

#[test]
fn diagnostic_setup_slim_delay_spares_other_pads_fresh_metadata_and_shutdown() -> io::Result<()> {
    for shutdown in [false, true] {
        let mut radio = discovery_radio(receiver("02fe").receiver_policy(42, 42)?, true, false);
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        begin_elite(&mut s, 9)?;
        begin_protected_discovery(&mut s, 2, SECOND, 7)?;
        s.r.io.frames.borrow_mut().clear();
        poll(&mut s, SECOND)?;
        assert_eq!(s.r.peers[&2].pending.borrow().len(), 2);
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
        if shutdown {
            s.prepare_sleep()?;
            s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), Instant::now())?;
        } else {
            let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
            s.wifi_packet(&mut encrypted(FIRST, 9, 1, &chunk), Instant::now())?;
        }
        let mut frames = s.r.io.frames.borrow_mut();
        assert_eq!(frames.len(), 2);
        let (header, body) = frames[1].split_first_chunk_mut::<26>().unwrap();
        let (_, command) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
        if shutdown {
            assert!(matches!(command, [5, SYSTEM, _, 1, 4, 5, SYSTEM, _, 1, 1]));
        } else {
            assert!(matches!(command, [1, SYSTEM, 5, 9, 0, 4, ..]));
        }
        assert!(!s.r.peers[&1].defer_first_poll.get());
    }
    Ok(())
}

#[test]
fn diagnostic_setup_separates_silence_rejections_and_replays_per_association() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![1, 36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    s.r.diagnostic = true;
    begin_protected_discovery(&mut s, 2, SECOND, 2)?;
    let peer = &s.r.peers[&2];
    let trace = peer.protected_setup.get().unwrap();
    assert_eq!(trace.polls_before, peer.polls);
    assert_eq!(trace.first_ack, None);
    assert_eq!(
        (
            trace.submitted,
            trace.authenticated,
            trace.invalid,
            trace.clear
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(peer.pending.borrow().len(), 3);
    s.clients
        .0
        .get_mut(&2)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .request = Some(expired_request());
    let setups = diagnose::tests::setup_events(|| s.tick())?;
    let [(false, counters)] = setups.as_slice() else {
        panic!("missing setup failure")
    };
    assert_eq!((counters.polls, counters.fresh, counters.queued), (0, 0, 3));
    assert!(!s.r.peers.contains_key(&2));
    assert!(s.clients.0[&1].input_ready());

    begin_protected_discovery(&mut s, 2, SECOND, 3)?;
    miss_then_ack(&mut s, SECOND)?;
    let status = gip::packet(3, SYSTEM, 4, &[0x80, 0, 0, 0]);
    // Reproduce the visible header shape of the first original receiver
    // frame. A synthetic wrong key exercises a known rejection stage.
    let mut previous = packet(SECOND, 0x5188, &[]);
    previous[30..32].copy_from_slice(&(44u16 << 4).to_le_bytes());
    previous[32] = 1;
    let header = previous[8..].try_into().unwrap();
    ccmp::Key::new(&[2; 16], 1)?.seal(&header, &[0; 64], &mut previous)?;
    let events = diagnose::tests::events(|| {
        for mut frame in [
            previous,
            packet(SECOND, 0x1188, &status),
            encrypted(SECOND, 3, 1, &status),
            encrypted(SECOND, 3, 1, &status), // replay
            packet(SECOND, 0x70, &wire::ENCRYPT_CONFIRM),
        ] {
            s.wifi_packet(&mut frame, Instant::now())?;
        }
        Ok(())
    })?;
    let mut rx = events
        .iter()
        .filter(|e| matches!(e, Evidence::ProtectedFrame { .. }));
    assert!(matches!(
        rx.next(),
        Some(Evidence::ProtectedFrame {
            sequence: 44,
            tid: 1,
            retry: false,
            body_bytes: 80,
            rejection: Some(ccmp::OpenError::VerificationFailed),
            ..
        })
    ));
    assert_eq!(
        rx.filter(|e| matches!(
            e,
            Evidence::ProtectedFrame {
                rejection: None,
                ..
            }
        ))
        .count(),
        2
    );
    let trace = s.r.peers[&2].protected_setup.get().unwrap();
    assert_eq!(
        trace.first_rejection,
        Some(ccmp::OpenError::VerificationFailed)
    );
    assert_eq!(trace.first_ack, Some(false));
    assert_eq!(
        (trace.authenticated, trace.fresh, trace.invalid, trace.clear),
        (2, 1, 1, 1)
    );
    assert_eq!((trace.submitted, trace.identify), (1, 0));
    assert_eq!(s.r.peers[&2].pending.borrow().len(), 2);
    // Polls alone can release both Identify copies without establishing
    // that either reached the controller.
    drain(&mut s, 2)?;
    let peer = &s.r.peers[&2];
    let trace = peer.protected_setup.get().unwrap();
    assert_eq!(peer.polls - trace.polls_before, 2);
    assert_eq!((trace.submitted, trace.identify, trace.fresh), (3, 2, 1));
    assert!(!s.clients.0[&2].input_ready());
    assert!(s.clients.0[&1].input_ready());
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn protected_status_preserves_identify_and_metadata_uses_the_same_wake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    poll(&mut s, FIRST)?; // Pause
    poll(&mut s, FIRST)?; // Identify
    let open_last = |s: &Session<Wifi<Recording>>| {
        let mut frame = s.r.io.frames.borrow().last().unwrap().clone();
        assert_eq!(&frame[..2], &[0x88, 0x42]);
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        let key = ccmp::Key::new(&[9; 16], 1).unwrap();
        let (pn, data) = key.open(header, body).unwrap();
        (pn.value, data.to_vec())
    };
    let (pn, identify) = open_last(&s);
    assert_eq!(&identify[..2], &[4, SYSTEM]);
    let mut battery = gip::packet(3, SYSTEM, 4, &[0x80, 0, 0, 0]);
    // Two bytes cannot begin a one-byte transfer. Keep Identify queued
    // when reassembly will reject the apparent first fragment.
    battery.extend([4, 0xf0, 5, 2, 1, 1, 2]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &battery), Instant::now())?;
    assert_eq!(open_last(&s), (pn + 1, identify));

    // The first fragment of a 186-byte metadata message requests an ACK.
    let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &chunk), Instant::now())?;
    let ack = vec![1, SYSTEM, 5, 9, 0, 4, SYSTEM, 2, 0, 0, 0, 184, 0];
    assert_eq!(open_last(&s), (pn + 2, ack));
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert!(s.clients.0[&1].awaiting_discovery());
    Ok(())
}

#[test]
fn delayed_protected_metadata_supersedes_queued_discovery_before_ack() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    poll(&mut s, FIRST)?; // Pause
    poll(&mut s, FIRST)?; // Identify
    // The request timer fires without any further polls. Then the initial
    // response finally arrives and grants one window for its fragment ACK.
    for seq in [5, 8, 11] {
        for request in [
            gip::packet(5, SYSTEM, seq, &[1]),
            gip::packet(5, SYSTEM, seq + 1, &[0]),
            gip::packet(4, SYSTEM, seq + 2, &[]),
        ] {
            s.r.gip(1, FIRST, true, &request)?;
        }
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 4);
    }
    let chunk = [4, 0xf0, 5, 2, 0xba, 1, 1, 2];
    s.wifi_packet(&mut encrypted(FIRST, 9, 1, &chunk), Instant::now())?;
    let mut frame = s.r.io.frames.borrow().last().unwrap().clone();
    let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
    let (_, data) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
    assert_eq!(data, [1, SYSTEM, 5, 9, 0, 4, SYSTEM, 2, 0, 0, 0, 184, 0]);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn idle_poll_ack_preserves_delivery_mode_and_command_priority() -> io::Result<()> {
    for (policy, secure) in [
        (receiver("02e6").receiver_policy(42, 42)?, false),
        (RadioPolicy::CARD, true),
        (intel_card().card_policy(FULL_TX), false),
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
        if secure {
            begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        } else {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
            let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
            s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), Instant::now())?;
        }
        drain(&mut s, 1)?;
        let fragment = gip::Reliable::start(4, SYSTEM, 2, vec![7; 186], Instant::now())?;
        let mut data = if secure {
            encrypted(FIRST, 9, 1, fragment.packet())
        } else {
            packet(FIRST, 0x1188, fragment.packet())
        };
        // A busy socket leaves the original ACK queued. It must use the
        // first poll without spending a retry or adding a second copy.
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.wifi_packet(&mut data, Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        s.r.io.frames.borrow_mut().clear();
        let at = Instant::now() + Duration::from_millis(40);
        let wake = || packet(FIRST, 0x11c8, &[1, 0]);
        s.wifi_packet(&mut wake(), at)?;
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        assert!(!s.clients.0[&1].endpoints[&0].rx.retrying(4));
        s.wifi_packet(&mut packet(FIRST, 0x19c8, &[1, 0]), at)?;
        assert_eq!(s.r.io.frames.borrow().len(), 1);
        let host = policy.delivery == ControllerDelivery::HostManaged;
        let later = at + Duration::from_millis(8);
        s.wifi_packet(&mut wake(), later)?;
        s.expire_wifi(later)?;
        assert_eq!(s.r.peers[&1].next_empty.is_some(), host);
        assert_eq!(s.clients.0[&1].endpoints[&0].rx.retrying(4), host);
        assert!(s.clients.0[&1].endpoints[&0].request.is_some());
        s.wifi_packet(&mut wake(), later + Duration::from_millis(8))?;
        let frames = s.r.io.frames.borrow();
        let acks: Vec<_> = frames.iter().filter(|f| f[0] == 0x88).cloned().collect();
        assert_eq!(acks.len(), 1 + usize::from(host));
        if secure && host {
            assert_ne!(&acks[0][26..34], &acks[1][26..34]);
        }
        let key = ccmp::Key::new(&[9; 16], 1)?;
        for mut frame in acks {
            let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
            assert_eq!(header[1] & 0x40 != 0, secure);
            let ack = if secure {
                key.open(header, body).unwrap().1
            } else {
                body
            };
            assert_eq!(ack, [1, SYSTEM, 2, 9, 0, 4, SYSTEM, 58, 0, 0, 0, 128, 0]);
        }
    }
    Ok(())
}

#[test]
fn protected_metadata_acks_follow_progress_in_the_same_wake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    let mut tx = gip::Reliable::start(4, SYSTEM, 5, metadata::SAMPLE.to_vec(), Instant::now())?;
    let key = ccmp::Key::new(&[9; 16], 1)?;
    for pn in 1..=4 {
        // Only the middle two fragments explicitly request an ACK. The
        // first follows a status message in the same encrypted payload.
        let mut fragment = tx.packet().to_vec();
        if pn == 1 || pn == 4 {
            fragment[1] &= !0x10;
        }
        let mut bytes = if pn == 1 {
            gip::packet(3, SYSTEM, 4, &[0x80])
        } else {
            Vec::new()
        };
        bytes.extend(fragment);
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &bytes), Instant::now())?;
        assert!(s.r.peers[&1].pending.borrow().is_empty());
        let mut sent = s.r.io.frames.borrow().last().unwrap().clone();
        let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
        let (_, data) = key.open(header, body).unwrap();
        let ack = tx.acknowledge(data[2], &data[4..], Instant::now());
        assert_eq!(
            ack,
            if pn == 4 {
                gip::TxAck::CompleteFragment
            } else {
                gip::TxAck::Send
            }
        );
    }
    s.wifi_packet(&mut encrypted(FIRST, 9, 5, tx.packet()), Instant::now())?;
    drain(&mut s, 1)?;
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 9, 6, &input), Instant::now())?;
    assert!(s.clients.0[&1].connected());
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
    Ok(())
}

#[test]
fn initial_identify_retry_replaces_only_the_previous_unsent_request() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), Instant::now())?;
    poll(&mut s, FIRST)?;
    // The pad stops polling while the first request's duplicate is queued.
    for sequence in 2..=4 {
        s.r.gip(1, FIRST, false, &[4, SYSTEM, sequence, 0])?;
    }
    poll(&mut s, FIRST)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [4, SYSTEM, 4, 0]
    );
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    Ok(())
}

#[test]
fn a_restarted_transfer_acknowledges_the_new_sequence_in_its_own_wake() -> io::Result<()> {
    for command in [4, 6] {
        let mut radio = Wifi::new(AP, vec![11], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        let fragment = |seq| packet(FIRST, 0x1188, &[command, 0xf0, seq, 2, 0xba, 1, 1, 2]);
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.wifi_packet(&mut fragment(5), Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        s.wifi_packet(&mut fragment(6), Instant::now())?;
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[26..],
            [1, SYSTEM, 6, 9, 0, command, SYSTEM, 2, 0, 0, 0, 184, 0]
        );
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn setup_preserves_a_complete_ack_and_retires_superseded_partial_acks() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let complete = gip::packet(6, SYSTEM | 0x10, 3, &[0, 0xc1, 0, 1, 0, 0]);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut packet(FIRST, 0x1188, &complete), Instant::now())?;
    // Two transfers begin within one wake. Only the last can make progress.
    let mut data = Vec::new();
    for seq in [4, 5] {
        data.extend([6, 0xf0, seq, 2, 4, 1, 2]);
    }
    s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [1, SYSTEM, 3, 9, 0, 6, SYSTEM, 6, 0, 0, 0, 0, 0]
    );
    poll(&mut s, FIRST)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..],
        [1, SYSTEM, 5, 9, 0, 6, SYSTEM, 2, 0, 0, 0, 2, 0]
    );
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn split_channel_leaves_a_wake_for_the_protected_metadata_terminator() -> io::Result<()> {
    for wifi in [1, 149] {
        let mut radio = Wifi::new(
            AP,
            vec![1],
            Recording {
                policy: intel_43f0().card_policy(FULL_TX),
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let watch =
            nm::StationWatch::new(nm::Handoff::Separate(vec![1, 6, 11])).with_station(Some(wifi));
        let guard = interface::Guard::new(Some(Arc::new(watch)));
        s.r.shared = true;
        s.confirm_channel(&guard);
        begin_protected_discovery(&mut s, 1, FIRST, 9)?;
        drain(&mut s, 1)?;
        let start = Instant::now() + Duration::from_millis(56);
        let at = |ms| start + Duration::from_millis(ms);
        let wake = || packet(FIRST, 0x11c8, &[1, 0]);
        // A burst of 8 ms wakes. Its last wake carries the last bytes
        // of a four-fragment message. The next 56 ms are off channel.
        for ms in [0, 8, 16] {
            s.wifi_packet(&mut wake(), at(ms))?;
        }
        let mut tx = gip::Reliable::start(4, SYSTEM, 5, metadata::SAMPLE.to_vec(), start)?;
        let key = ccmp::Key::new(&[9; 16], 1)?;
        for (pn, ms) in (1..).zip([24, 32, 40, 48]) {
            s.r.io.frames.borrow_mut().clear();
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, tx.packet()), at(ms))?;
            let last = ms == 48;
            if last && wifi == 149 {
                assert!(s.r.io.frames.borrow().is_empty());
                assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
                s.wifi_packet(&mut wake(), at(104))?;
            }
            let mut frames = s.r.io.frames.borrow_mut();
            assert_eq!(frames.len(), 1);
            let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
            let (_, ack) = key.open(header, body).unwrap();
            assert_eq!(&ack[..7], &[1, SYSTEM, 5, 9, 0, 4, SYSTEM]);
            assert_eq!(
                tx.acknowledge(5, &ack[4..], at(ms)),
                if last {
                    gip::TxAck::CompleteFragment
                } else {
                    gip::TxAck::Send
                }
            );
        }
        assert!(s.clients.0[&1].awaiting_discovery());
        s.wifi_packet(&mut encrypted(FIRST, 9, 5, tx.packet()), at(112))?;
        assert!(!s.clients.0[&1].awaiting_discovery());
        let report = gip::packet(0x20, 0, 1, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 9, 6, &report), at(120))?;
        assert!(s.clients.0[&1].input_ready());
    }
    Ok(())
}

#[test]
fn stalled_setup_sends_only_the_latest_cumulative_ack() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_protected_discovery(&mut s, 1, FIRST, 9)?;
    drain(&mut s, 1)?;
    let first = [4, 0xf0, 5, 2, 4, 1, 2];
    for pn in 1..=20 {
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &first), Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    }
    let last = [4, 0xb0, 5, 2, 2, 3, 4];
    s.wifi_packet(&mut encrypted(FIRST, 9, 21, &last), Instant::now())?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    let mut sent = s.r.io.frames.borrow().last().unwrap().clone();
    let (header, body) = sent.split_first_chunk_mut::<26>().unwrap();
    let (_, data) = ccmp::Key::new(&[9; 16], 1)?.open(header, body).unwrap();
    assert_eq!(data, [1, SYSTEM, 5, 9, 0, 4, SYSTEM, 4, 0, 0, 0, 0, 0]);
    Ok(())
}

#[test]
fn rejoin_only_corroborates_a_silent_gap_between_delivered_reports() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy: mt7922_card().card_policy(FULL_TX),
            ..Recording::default()
        },
    );
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let mut now = Instant::now();
    s.expire_wifi(now)?;
    assert!(s.r.peers[&1].learning);
    assert!(!s.r.peers[&1].series_default);
    let ms = Duration::from_millis;
    let report = |pn, seq| encrypted(FIRST, 1, pn, &gip::packet(0x20, 0, seq, &[0; 14]));
    let mut seq = 221;
    let mut pn = 2;
    for advance in [1, 25] {
        for _ in 0..10 {
            now += ms(8);
            seq += 1;
            pn += 1;
            s.wifi_packet(&mut report(pn, seq), now)?;
        }
        let before = s.r.peers[&1].last_seen;
        s.wifi_packet(&mut packet(FIRST, 0x20, &[0; 14]), now + ms(185))?;
        s.wifi_packet(&mut report(pn, seq), now + ms(197))?;
        assert!(!s.r.peers[&1].every_wake());
        assert_eq!(s.r.peers[&1].last_seen, before);
        now += ms(202);
        seq = ((u16::from(seq) + advance - 1) % 255 + 1) as u8;
        pn += 1;
        s.wifi_packet(&mut report(pn, seq), now)?;
        assert_eq!(s.r.peers[&1].every_wake(), advance == 25);
    }
    Ok(())
}

#[test]
fn reassociation_preserves_live_key_replay_state_and_timeout() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    let seen = s.r.peers[&1].last_seen;
    let request = seen + Duration::from_millis(180);
    s.r.io.frames.borrow_mut().clear();
    // A saved address alone cannot initiate or replace a session this way.
    for mut bad in [
        packet(SECOND, 0x20, &[0; 14]),
        packet(FIRST, 0x20, &[0; 9]),
        packet(FIRST, 0x4020, &[0; 14]),
    ] {
        s.wifi_packet(&mut bad, request)?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0x40, &[0; 12]), request)?;
    s.wifi_packet(&mut packet(FIRST, 0x20, &[0; 14]), request)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    assert_eq!(s.r.io.frames.borrow()[0][0], 0x50);
    assert_eq!(
        s.r.io.frames.borrow()[1],
        wire::frame(0x30, AP, FIRST, &wire::ASSOC_RESPONSE)
    );
    assert_eq!(s.r.peers[&1].last_seen, seen);
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    for pn in [2, 3] {
        s.wifi_packet(&mut encrypted(FIRST, 1, pn, &input), request)?;
    }
    let wireless = s.clients.0[&1].wireless(request);
    assert_eq!(wireless.input_reports, 2);
    assert!(wireless.history.recent_disconnects.is_empty());
    s.wifi_packet(
        &mut packet(FIRST, 0x20, &[0; 14]),
        request + Duration::from_secs(1),
    )?;
    assert!(s.expire_wifi(request + Duration::from_secs(2))?);
    assert!(s.r.peers.is_empty());
    Ok(())
}

#[test]
fn repeated_poll_does_not_consume_the_next_command_or_extend_the_link() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let mut request = packet(FIRST, 0x11c8, &[1, 0]);
    s.wifi_packet(&mut request, now)?;
    let cmd = gip::packet(5, SYSTEM, 2, &[0]);
    s.r.gip(1, FIRST, false, &cmd)?;
    request[9] |= 8;
    s.wifi_packet(&mut request, now + Duration::from_micros(200))?;
    let station = &s.r.peers[&1];
    assert_eq!(station.pending.borrow().len(), 1);
    assert_eq!(station.last_seen, now);
    assert_eq!(station.polls, 1);
    // A retry with a new sequence can be the first copy we heard.
    request[8 + 22] = 16;
    s.wifi_packet(&mut request, now + Duration::from_millis(8))?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], cmd);
    Ok(())
}

#[test]
fn acknowledged_identify_yields_the_next_wake_only_for_matching_status() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let cmd = gip::packet(4, SYSTEM, 1, &[]);
    s.r.gip(1, FIRST, false, &cmd)?;
    poll(&mut s, FIRST)?;
    let mut status = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
    status.extend_from_slice(s.r.io.frames.borrow().last().unwrap());
    // A rejected retry never went on air. Its sequence must not claim
    // the original's acknowledgment or invalidate it when it arrives.
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    poll(&mut s, FIRST)?;
    let mut stale = status.clone();
    stale[11 + 22] = 16;
    s.wifi_packet(&mut stale, Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.wifi_packet(&mut status, Instant::now())?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(())
}

#[test]
fn identify_gets_one_extra_poll_and_fresh_sequence_only_for_that_peer() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0, &[0; 14]), Instant::now())?;
    }
    let command = gip::packet(4, SYSTEM, 1, &[]);
    s.r.io.frames.borrow_mut().clear();
    s.r.gip(1, FIRST, false, &command)?;
    poll(&mut s, FIRST)?;
    poll(&mut s, SECOND)?;
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    let sent = s.r.io.frames.borrow();
    assert_eq!(sent.len(), 4);
    for i in [0, 2] {
        assert_eq!(&sent[i][4..10], FIRST);
        assert_eq!(&sent[i][24..26], [6, 0]);
        assert_eq!(&sent[i][26..], command);
    }
    assert_eq!(&sent[0][22..24], [0, 0]);
    assert_eq!(&sent[2][22..24], [16, 0]);
    assert_eq!(&sent[1][4..10], SECOND);
    assert_eq!((sent[1][0], sent[3][0]), (0xc8, 0xc8));
    Ok(())
}

#[test]
fn setup_retry_stops_on_metadata_or_confirmation_and_never_replays_outputs() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    s.r.gip(1, FIRST, false, &[4, SYSTEM, 1, 0])?;
    poll(&mut s, FIRST)?;
    let mut reply = gip::packet(3, SYSTEM, 1, &[0x80, 0, 0, 0]);
    reply.extend(gip::packet(4, SYSTEM, 2, &[0; 8]));
    s.r.received(1, Instant::now(), &reply)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    for command in [
        gip::packet(5, SYSTEM, 2, &[4]), // power off
        gip::packet(5, SYSTEM, 2, &[0]), // START
        crate::session::security_complete(0, 3),
        gip::packet(4, SYSTEM | 1, 4, &[]), // accessory
    ] {
        s.r.gip(1, FIRST, false, &command)?;
        poll(&mut s, FIRST)?;
        poll(&mut s, FIRST)?;
        assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    }
    s.r.gip(1, FIRST, false, &[4, SYSTEM, 5, 0])?;
    s.r.install_key(1, &[9; 16], 1)?;
    poll(&mut s, FIRST)?;
    s.r.enable_encryption(1, FIRST)?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    s.r.gip(1, FIRST, true, &[5, SYSTEM, 6, 1, 0])?;
    poll(&mut s, FIRST)?;
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[..2], [0x88, 0x42]);
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(())
}

#[test]
fn protected_identify_uses_distinct_nonces_even_if_retry_is_cancelled() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.associate(1, FIRST)?;
    radio.install_key(1, &[9; 16], 1)?;
    radio.enable_encryption(1, FIRST)?;
    let key = ccmp::Key::new(&[9; 16], 1)?;
    let mut send = |sequence: u8, cancel| -> io::Result<()> {
        let identify = [4, SYSTEM, sequence, 0];
        radio.io.frames.borrow_mut().clear();
        radio.gip(1, FIRST, true, &identify)?;
        radio.received(1, Instant::now(), &[])?;
        radio.enable_encryption(1, FIRST)?; // duplicate confirmation
        if cancel {
            radio.received(1, Instant::now(), &[4, SYSTEM, 2, 1, 1])?;
        } else {
            radio
                .peers
                .get_mut(&1)
                .unwrap()
                .respond(&radio.io, Instant::now(), false, false)?;
        }
        let mut frames = radio.io.frames.borrow_mut();
        let pn = 2 * u64::from(sequence) - 1;
        for (i, expected) in [(0, pn), (2, pn + 1)] {
            if i == 2 && cancel {
                assert_eq!(frames[i][0], 0xc8);
                continue;
            }
            let (header, body) = frames[i].split_first_chunk_mut::<26>().unwrap();
            let (number, command) = key.open(header, body).unwrap();
            assert_eq!((number.tid, number.value), (6, expected));
            assert_eq!(command, identify);
        }
        Ok(())
    };
    send(1, true)?;
    send(2, false)
}

#[test]
fn audio_channels_measure_a_resting_authenticated_headset_without_faking_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    radio.audio_channels = Some(Box::new(audio_channels::Learning::new(Mode::Independent)));
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    start_gamepad(&mut s, 2, &metadata::series_example((5, 9), true))?;
    let mut status = [0; 35];
    status[..6].copy_from_slice(&[0x8b, 2, 0, 0, 1, 0x42]);
    let active = gip::packet(3, SYSTEM | gip::ACME, 8, &status);
    s.wifi_packet(&mut encrypted(FIRST, 9, 2, &active), Instant::now())?;
    drain(&mut s, 1)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    assert!(s.clients.0[&1].gamepad_ready() && !s.clients.0[&1].input_ready());
    for n in 0..=13 {
        s.r.peers[&1].audio.set(status::AudioDelivery {
            submitted: 615 * n,
            superseded: 10 * n,
            ..Default::default()
        });
        s.confirm_channel(&guard);
        s.audio_maintenance(&guard, now + Duration::from_secs(n * 5))?;
    }
    assert!(guard.audio.lock().unwrap().is_some());
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}
