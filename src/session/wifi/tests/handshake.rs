// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn delayed_confirmation_limits_null_retries_for_one_saved_peer_only() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy: mt7922_card().card_policy(FULL_TX),
            ..Recording::default()
        },
    );
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let now = Instant::now();
    let at = |n| now + Duration::from_millis(n);
    let wake = |mac| packet(mac, 0x11c8, &[1, 0]);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    for i in 1..=32 {
        s.wifi_packet(&mut wake(FIRST), at(i * 8))?;
    }
    s.expire_wifi(at(300))?;
    assert!(!s.r.peers[&1].setup_recovery);
    let link = Link::key_installed(3, at(300));
    s.clients.0.get_mut(&1).unwrap().link = link;
    s.r.install_key(1, &[7; 16], 1)?;
    s.expire_wifi(at(1299))?;
    assert!(!s.r.peers[&1].setup_recovery);
    s.expire_wifi(at(1300))?;
    assert!(!s.r.peers[&1].setup_recovery);
    s.wifi_packet(&mut wake(FIRST), at(1300))?;
    s.expire_wifi(at(1300))?;
    assert!(s.r.peers[&1].setup_recovery);
    assert!(s.clients.0[&1].link == link);
    for n in 1..=3 {
        s.wifi_packet(&mut wake(FIRST), at(1301 + n * 8))?;
    }
    assert_eq!(s.r.io.single_attempt_nulls.get(), 2);
    let p = s.r.peers.get_mut(&1).unwrap();
    let timeout = Duration::from_millis(5);
    assert_eq!(
        p.wake_timeout(&s.r.io, at(1328), timeout)?,
        Duration::from_micros(1000)
    );
    // A real command arriving during the fractional wait preempts the
    // predicted null and still requires the controller's next poll.
    p.queue(AP, false, &[5, SYSTEM, 1, 1, 1])?;
    p.wake_timeout(&s.r.io, at(1330), timeout)?;
    assert_eq!(p.pending.borrow().len(), 1);
    assert_eq!(p.last_seen, at(1325));
    assert_eq!(s.r.io.single_attempt_nulls.get(), 2);
    s.wifi_packet(&mut wake(FIRST), at(1333))?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0x88);
    assert!(s.clients.0[&1].link == link);
    s.remove(1, "test timeout")?;
    // The slot can be reused. A different pad must not spend this retry.
    for (mac, expected) in [(SECOND, false), (FIRST, true), (FIRST, false)] {
        s.wifi_packet(&mut packet(mac, 0, &[0; 14]), at(2000))?;
        s.wifi_packet(&mut wake(mac), at(2010))?;
        assert_eq!(s.r.peers[&1].setup_recovery, expected);
        s.remove(1, "test timeout")?;
    }
    assert!(s.r.setup_retry.is_empty());
    Ok(())
}

#[test]
fn original_receiver_retries_a_lost_read_until_the_existing_stage_deadline() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![6],
        Recording {
            policy: receiver("02e6").receiver_policy(42, 42)?,
            ..Recording::default()
        },
    );
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    let response = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &response), Instant::now())?;
    drain(&mut s, 1)?;
    let ep = &s.clients.0[&1].endpoints[&0];
    let deadline = ep.auth_deadline.unwrap();
    let tx = ep.tx.as_ref().unwrap();
    assert_eq!(tx.progress(), (0, 14));
    let initial = tx.packet().to_vec();
    let start = tx.last_sent();
    // The original receiver lost every delivery ACK during the first second.
    // Continue polling, including a transient rejection of one submission.
    let mut retries = vec![];
    for ms in (100..=2500).step_by(100) {
        let at = start + Duration::from_millis(ms);
        tick_security(&mut s, at)?;
        if !s.r.peers[&1].pending.borrow().is_empty() {
            retries.push(ms);
            if ms == 1700 {
                s.r.io.error.set(Some(nix::libc::ENOBUFS));
                poll(&mut s, FIRST)?;
                assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
            }
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
            assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], initial);
        }
    }
    assert_eq!(retries, [100, 200, 300, 500, 900, 1700, 2500]);
    // The ACK races the last retry. It cancels the queued packet without
    // advancing authentication, refreshing the deadline or exposing input.
    let late = start + Duration::from_millis(3300);
    tick_security(&mut s, late)?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    let ack = gip::packet(1, SYSTEM, 2, &[0, 6, SYSTEM, 14, 0, 0, 0, 14, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), late)?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert!(ep.tx.is_none() && s.r.peers[&1].pending.borrow().is_empty());
    assert_eq!(ep.auth_deadline, Some(deadline));
    assert_eq!(ep.security.as_ref().unwrap().waiting_for(), "device Hello");
    assert!(!s.clients.0[&1].connected());
    tick_security(&mut s, deadline)?;
    s.tick()?;
    assert!(s.r.peers.is_empty());
    Ok(())
}

#[test]
fn stalled_incoming_fragment_prioritizes_its_ack_and_retries_pause_only_on_live_reports()
-> io::Result<()> {
    for product in [0x02d1, 0x02ea] {
        let mut radio = Wifi::new(AP, vec![6], Recording::default());
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        begin_pad_security(&mut s, 1, FIRST, product)?;
        connect(&mut s, 2, SECOND, 2)?;
        // Both reads were acknowledged. The first fragment of an 825-byte
        // response arrived, then progress stopped at 58 bytes.
        for (sequence, data) in [
            (1, vec![0, 0xc1, 0, 1, 0, 0]),
            (2, crate::security::tests::client_data(2, 1, &[7; 80])),
        ] {
            let reply = gip::packet(6, 0x30, sequence, &data);
            s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
            drain(&mut s, 1)?;
            let ack = gip::packet(1, SYSTEM, sequence + 1, &[0, 6, SYSTEM, 14, 0, 0, 0, 14, 0]);
            s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
        }
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.tx.is_none());
        let deadline = ep.auth_deadline;
        let mut response = gip::Reliable::start(6, SYSTEM, 3, vec![0; 825], Instant::now())?;
        s.wifi_packet(
            &mut packet(FIRST, 0x1188, response.packet()),
            Instant::now(),
        )?;
        let initial = s.r.io.frames.borrow().last().unwrap()[26..].to_vec();
        assert_eq!(
            initial,
            [1, SYSTEM, 3, 9, 0, 6, SYSTEM, 58, 0, 0, 0, 255, 2]
        );
        let now = Instant::now();
        s.expire_wifi(now)?;
        assert!(s.r.peers[&1].next_empty.is_none());
        let late = now + Duration::from_millis(110);
        tick_security(&mut s, late)?;
        s.expire_wifi(late)?;
        assert!(s.r.peers[&1].next_empty.is_some());
        s.r.io.frames.borrow_mut().clear();
        // Deliver the queued cumulative ACK before any recovery command.
        for seq in 1..=4 {
            let report = gip::packet(0x20, 0, seq, &[seq; 14]);
            s.wifi_packet(&mut packet(FIRST, 0x1188, &report), late)?;
            if seq == 1 {
                assert!(!s.r.peers[&1].pause_retried);
                assert_eq!(s.r.io.frames.borrow()[0][26..], initial);
            }
        }
        let pauses =
            s.r.io
                .frames
                .borrow()
                .iter()
                .filter(|f| matches!(f.get(26..), Some([5, SYSTEM, _, 1, 1])))
                .count();
        assert_eq!(pauses, usize::from(product == 0x02d1));
        assert_eq!(
            response.acknowledge(3, &initial[4..], late),
            gip::TxAck::Send
        );
        s.wifi_packet(&mut packet(FIRST, 0x1188, response.packet()), late)?;
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[33..37],
            &[116, 0, 0, 0]
        );
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.auth_deadline, deadline);
        assert!(!ep.authentication_retrying(late));
        assert!(ep.pad.is_none() && s.r.peers[&1].key.is_none());
        assert!(s.clients.0[&2].input_ready());
    }
    Ok(())
}

#[test]
fn original_pad_pauses_reporting_before_security_even_when_sticks_are_moving() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    for seq in 1..=125 {
        let report = gip::packet(0x20, 0, seq, &[seq; 14]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &report), Instant::now())?;
    }
    let frames = s.r.io.frames.borrow();
    let commands: Vec<_> = frames
        .iter()
        .filter(|f| f[0] == 0x88)
        .map(|f| &f[26..])
        .filter(|p| matches!(p[0], 5 | 6))
        .collect();
    assert!(matches!(
        &commands[..],
        [
            [5, SYSTEM, _, 1, 0],
            [5, SYSTEM, _, 1, 1],
            [6, 0x30, 1, 58, ..],
        ]
    ));
    let ep = &s.clients.0[&1].endpoints[&0];
    assert!(ep.pad.is_none() && ep.security_sequence == 1);
    assert_eq!(ep.auth_deadline, deadline);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert_eq!(s.snapshot(Instant::now()).connected, 0);
    Ok(())
}

#[test]
fn other_gamepads_keep_their_original_start_sequence() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_pad_security(&mut s, 1, FIRST, 0x02ea)?;
    let frames = s.r.io.frames.borrow();
    assert_eq!(&frames.last().unwrap()[26..30], [6, 0x30, 1, 58]);
    assert!(
        !frames
            .iter()
            .any(|f| matches!(f.get(26..), Some([5, SYSTEM, _, 1, 1])))
    );
    Ok(())
}

#[test]
fn hello_fragment_retires_the_read_even_if_delivery_ack_was_lost() -> io::Result<()> {
    for acknowledged in [true, false] {
        let mut radio = Wifi::new(AP, vec![11], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        begin_security(&mut s, 1, FIRST)?;
        let response = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &response), Instant::now())?;
        drain(&mut s, 1)?;
        let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
        let ack = gip::packet(1, SYSTEM, 2, &[0, 6, SYSTEM, 14, 0, 0, 0, 14, 0]);
        if acknowledged {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
        } else {
            // A late fragment of a different response cannot cancel the read.
            let stale = [6, 0xf0, 6, 8, 90, 0, 0xc2, 0, 3, 0, 84, 3, 1];
            s.wifi_packet(&mut packet(FIRST, 0x1188, &stale), Instant::now())?;
            assert!(s.clients.0[&1].endpoints[&0].tx.is_some());
        }
        // Real reassociation: device response #8 answered host request #2.
        let hello = crate::security::tests::client_data(2, 1, &[7; 80]);
        let mut first = vec![6, 0xf0, 8, 58, 90];
        first.extend(&hello[..58]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &first), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
        let later = Instant::now() + Duration::from_secs(3);
        tick_security(&mut s, later)?;
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), later)?;
        assert!(!s.expire_wifi(later)?);
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[26..30],
            [1, SYSTEM, 8, 9]
        );
        let ep = &s.clients.0[&1].endpoints[&0];
        assert!(ep.tx.is_none());
        assert_eq!(ep.auth_deadline, deadline);
        let mut last = vec![6, 0xb0, 8, 32, 58];
        last.extend(&hello[58..]);
        for data in [last, vec![6, 0xa0, 8, 0, 90]] {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &data), later)?;
        }
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.security_sequence, 3);
        assert_eq!(
            ep.security.as_ref().unwrap().waiting_for(),
            "device certificate"
        );
        assert!(s.r.peers[&1].key.is_none());
    }
    Ok(())
}

#[test]
fn split_channel_device_hello_needs_its_terminator_before_the_next_request() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![1], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    let watch = nm::StationWatch::new(nm::Handoff::Separate(vec![1, 6])).with_station(Some(6));
    let guard = interface::Guard::new(Some(Arc::new(watch)));
    guard.transition(interface::Transition::Shared);
    s.confirm_channel(&guard);
    let start = Instant::now() + Duration::from_millis(56);
    let at = |ms| start + Duration::from_millis(ms);
    let wake = || packet(FIRST, 0x11c8, &[1, 0]);
    for ms in [0, 8] {
        s.wifi_packet(&mut wake(), at(ms))?;
    }
    // A complete, unfragmented reply has no terminator to wait for.
    let response = gip::packet(6, 0x30, 7, &[0, 0xc1, 0, 1, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &response), at(16))?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..29],
        [1, SYSTEM, 7]
    );
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    // The short GET needs a separate response even after a transport
    // ACK. Send it early enough to hear that response in the same burst.
    s.r.io.frames.borrow_mut().clear();
    for ms in [24, 32, 40, 48] {
        s.wifi_packet(&mut wake(), at(ms))?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut wake(), at(104))?;
    assert_eq!(&s.r.io.frames.borrow()[0][26..30], [6, 0x30, 2, 14]);
    for ms in [112, 120, 128] {
        s.wifi_packet(&mut wake(), at(ms))?;
    }
    let hello = crate::security::tests::client_data(2, 1, &[7; 80]);
    let mut first = vec![6, 0xf0, 8, 58, 90];
    first.extend(&hello[..58]);
    let mut last = vec![6, 0xb0, 8, 32, 58];
    last.extend(&hello[58..]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &first), at(136))?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[33..37],
        [58, 0, 0, 0]
    );
    s.r.io.frames.borrow_mut().clear();
    s.wifi_packet(&mut packet(FIRST, 0x1188, &last), at(144))?;
    s.wifi_packet(&mut wake(), at(152))?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut wake(), at(208))?;
    assert_eq!(
        &s.r.io.frames.borrow()[0][26..],
        [1, SYSTEM, 8, 9, 0, 6, SYSTEM, 90, 0, 0, 0, 0, 0]
    );
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.auth_deadline, deadline);
    assert_eq!(ep.security_sequence, 2);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &[6, 0xa0, 8, 0, 90]), at(216))?;
    assert_eq!(s.clients.0[&1].endpoints[&0].security_sequence, 3);
    assert!(s.r.peers[&1].key.is_none());
    Ok(())
}

#[test]
fn device_ack_supersedes_a_queued_hello_retry_in_the_same_wake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    // The transport ACK was lost. A retry is waiting for a poll when
    // the controller's actual security response arrives.
    let tx = s.clients.0[&1].endpoints[&0].tx.as_ref().unwrap();
    s.r.gip(1, FIRST, false, tx.packet())?;
    let reply = gip::packet(6, SYSTEM | 0x10, 1, &[0, 0xc1, 0, 1, 0, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
    let ack = [1, SYSTEM, 1, 9, 0, 6, SYSTEM, 6, 0, 0, 0, 0, 0];
    assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], ack);
    drain(&mut s, 1)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..30],
        [6, 0x30, 2, 14]
    );
    assert!(s.r.peers[&1].key.is_none());
    Ok(())
}

#[test]
fn delayed_hello_ack_cannot_advance_the_v2_handshake() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_pad_security(&mut s, 1, FIRST, 0x02ea)?;
    let ack = |seq| gip::packet(6, 0x30, seq, &[0, 0xc1, 0, 1, 0, 0]);
    let mut upgrade = crate::security::tests::client_data(2, 2, &[0; 80]);
    upgrade[3] = 0x22;
    // The device's sequence is independent and can wrap on reconnect.
    for data in [ack(254), gip::packet(6, 0x30, 255, &upgrade)] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
        drain(&mut s, 1)?;
    }
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(254)), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.security_sequence, 3);
    assert_eq!(ep.auth_deadline, deadline);
    assert_eq!(
        ep.security.as_ref().unwrap().waiting_for(),
        "Hello acknowledgment"
    );
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(1)), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.security_sequence, 4);
    assert_eq!(ep.security.as_ref().unwrap().waiting_for(), "device Hello");
    Ok(())
}

#[test]
fn ignored_security_message_does_not_consume_the_reply_sequence() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![11], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_security(&mut s, 1, FIRST)?;
    let stale = gip::packet(6, 0x30, 1, &[0, 0xc2, 0, 2, 0, 4, 2, 1, 0, 0]);
    let reply = gip::packet(6, 0x30, 1, &[0, 0xc1, 0, 1, 0, 0]);
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &stale), Instant::now())?;
    assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
    for _ in 0..2 {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
        assert_eq!(
            &s.r.io.frames.borrow().last().unwrap()[26..30],
            [1, SYSTEM, 1, 9]
        );
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.security.as_ref().unwrap().waiting_for(), "device Hello");
        assert_eq!(ep.security_sequence, 2);
        drain(&mut s, 1)?;
    }
    Ok(())
}

#[test]
fn failed_security_reply_releases_only_a_saved_peers_association() -> io::Result<()> {
    for saved in [true, false] {
        let mut radio = Wifi::new(AP, vec![11, 36], Recording::default());
        let mut bonds = Bonds::fixture([FIRST].into_iter().chain(saved.then_some(SECOND)));
        if !saved {
            bonds.invite(SECOND, Instant::now());
        }
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
        connect(&mut s, 1, FIRST, 1)?;
        begin_security(&mut s, 2, SECOND)?;
        let before = s.bonds.credential(SECOND);
        s.r.io.frames.borrow_mut().clear();
        let invalid = gip::packet(6, 0x30, 1, &[0, 0xc1, 0, 2, 0, 0]);
        s.wifi_packet(&mut packet(SECOND, 0x1188, &invalid), Instant::now())?;
        s.tick()?;
        assert!(!s.r.peers.contains_key(&2));
        assert!(s.clients.0[&1].input_ready());
        assert!(s.r.io.changes.borrow().is_empty());
        assert!(s.bonds.credential(SECOND) == before);
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(saved));
        if saved {
            assert_eq!(
                s.r.io.frames.borrow()[0],
                wire::frame(0xa0, AP, SECOND, &[1, 0])
            );
        }
        assert!(
            s.last_disconnect
                .as_ref()
                .unwrap()
                .ends_with("(security exchange failed)")
        );
        if saved {
            // A fresh association can reuse the slot, but it still needs
            // a new exchange before any input is accepted.
            begin_security(&mut s, 2, SECOND)?;
            let ep = &s.clients.0[&2].endpoints[&0];
            assert_eq!(
                ep.security.as_ref().unwrap().waiting_for(),
                "Hello acknowledgment"
            );
            assert!(s.r.peers[&2].key.is_none());
            assert_eq!(s.snapshot(Instant::now()).connected, 1);
            assert!(s.clients.0[&1].input_ready());
        }
    }
    Ok(())
}

#[test]
fn stalled_saved_handshake_requests_a_fresh_association_only_for_that_peer() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 1], Recording::default());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    begin_security(&mut s, 2, SECOND)?;
    let deadline = s.clients.0[&2].endpoints[&0].auth_deadline;
    let invalid = gip::packet(1, SYSTEM, 1, &[0, 6, SYSTEM, 59, 0, 0, 0, 58, 0]);
    s.wifi_packet(&mut packet(SECOND, 0x1188, &invalid), Instant::now())?;
    assert_eq!(s.clients.0[&2].endpoints[&0].auth_deadline, deadline);
    // This acknowledges all 58 bytes of the host Hello. The controller
    // must still send a separate security reply before we advance.
    let ack = gip::packet(1, SYSTEM, 1, &[0, 6, SYSTEM, 58, 0, 0, 0, 58, 0]);
    let delivered = Instant::now();
    s.wifi_packet(&mut packet(SECOND, 0x1188, &ack), delivered)?;
    // This first Hello acknowledgment can take over two seconds. Neither
    // its transport ACK nor ongoing wakes shorten its four-second window.
    let later = delivered + Duration::from_secs(3);
    for mac in [FIRST, SECOND] {
        s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), later)?;
    }
    assert!(!s.expire_wifi(later)?);
    let ep = s
        .clients
        .0
        .get_mut(&2)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    assert!(ep.tx.is_none());
    assert_eq!(ep.auth_deadline, deadline);
    assert_eq!(
        ep.security.as_ref().unwrap().waiting_for(),
        "Hello acknowledgment"
    );
    assert!(s.r.peers[&2].key.is_none());
    ep.auth_deadline = Some(Instant::now());
    s.r.io.frames.borrow_mut().clear();
    s.tick()?;
    assert!(s.clients.0[&1].connected());
    assert!(!s.r.peers.contains_key(&2));
    assert_eq!(
        *s.r.io.frames.borrow(),
        [wire::frame(0xa0, AP, SECOND, &[1, 0])]
    );
    assert!(s.r.io.changes.borrow().is_empty());
    connect(&mut s, 2, SECOND, 2)?;
    assert_eq!(s.snapshot(Instant::now()).connected, 2);
    Ok(())
}

#[test]
fn security_ack_delivers_the_next_fragment_without_an_extra_poll() -> io::Result<()> {
    use crate::security::tests::client_data;

    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let (_, certificate, _) = crate::trust::tests::v1_device(crate::trust::Issuer::Unknown)?;
    begin_security(&mut s, 1, FIRST)?;
    let device_ack = |sequence| gip::packet(6, 0x30, sequence, &[0, 0xc1, 0, 1, 0, 0]);
    for data in [
        device_ack(1),
        gip::packet(6, 0x30, 2, &client_data(2, 1, &[7; 80])),
        gip::packet(6, 0x30, 3, &client_data(3, 1, &certificate)),
    ] {
        s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
        drain(&mut s, 1)?;
        let ep = &s.clients.0[&1].endpoints[&0];
        if ep.security_sequence < 4 {
            // A GET can have a large fragmented response, even after the
            // controller acknowledges the short request.
            let deadline = ep.auth_deadline;
            let ack = gip::packet(
                1,
                SYSTEM,
                ep.security_sequence,
                &[0, 6, SYSTEM, 14, 0, 0, 0, 14, 0],
            );
            s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
            assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
        }
    }
    // Original 045e:02d1 host key transfer. The last ACK has a nonzero
    // receive window even though all 274 bytes have been acknowledged.
    let initial = s.clients.0[&1].endpoints[&0].auth_deadline;
    for (offset, window) in [(58u16, 227), (116, 169), (174, 111), (232, 53), (274, 11)] {
        let [lo, hi] = offset.to_le_bytes();
        let ack = gip::packet(1, SYSTEM, 4, &[0, 6, SYSTEM, lo, hi, 0, 0, window, 0]);
        let at = Instant::now();
        s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), at)?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.auth_deadline, initial);
        let expected = ep.tx.as_ref().unwrap().packet();
        assert_eq!(&s.r.io.frames.borrow().last().unwrap()[26..], expected);
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    let tx = ep.tx.as_mut().unwrap();
    assert_eq!(tx.progress(), (274, 274));
    assert!(
        gip::Frame::decode(tx.packet())
            .unwrap()
            .0
            .payload
            .is_empty()
    );
    // The real pad took another 650 ms to acknowledge the key. Do not
    // duplicate the completed transfer or infer authentication from the ACK.
    assert!(matches!(
        tx.tick(
            tx.last_sent() + Duration::from_millis(650),
            ep.auth_deadline
        ),
        gip::Retry::Wait
    ));
    assert!(s.r.peers[&1].key.is_none());
    let deadline = ep.auth_deadline;
    // A repeated final ACK asks for the terminator again. If the socket
    // is busy, the actual device ACK must cancel that queued copy.
    let ack = gip::packet(1, SYSTEM, 4, &[0, 6, SYSTEM, 18, 1, 0, 0, 11, 0]);
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack), Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &device_ack(4)), Instant::now())?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..30],
        [1, SYSTEM, 4, 9]
    );
    drain(&mut s, 1)?;
    assert_eq!(
        &s.r.io.frames.borrow().last().unwrap()[26..30],
        [6, 0x30, 5, 50]
    );
    // All SET acknowledgments look identical. Neither a repeated key
    // ACK nor a delayed Hello ACK can acknowledge the host Finished.
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    for previous in [4, 1] {
        s.wifi_packet(
            &mut packet(FIRST, 0x1188, &device_ack(previous)),
            Instant::now(),
        )?;
        let ep = &s.clients.0[&1].endpoints[&0];
        assert_eq!(ep.security_sequence, 5, "late ACK {previous}");
        assert_eq!(ep.auth_deadline, deadline);
        assert_eq!(
            ep.security.as_ref().unwrap().waiting_for(),
            "host Finished acknowledgment"
        );
    }
    s.wifi_packet(&mut packet(FIRST, 0x1188, &device_ack(5)), Instant::now())?;
    let ep = &s.clients.0[&1].endpoints[&0];
    assert_eq!(ep.security_sequence, 6);
    assert_eq!(
        ep.security.as_ref().unwrap().waiting_for(),
        "device Finished"
    );
    assert!(s.r.peers[&1].key.is_none());
    Ok(())
}

#[test]
fn late_security_ack_retires_only_the_acknowledged_retry() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), Instant::now())?;
    drain(&mut s, 1)?;
    let tx = gip::Reliable::start(6, SYSTEM, 5, vec![1; 90], Instant::now())?;
    let first = tx.packet().to_vec();
    let ack = |sequence, offset, window| {
        gip::packet(
            1,
            SYSTEM,
            sequence,
            &[0, 6, SYSTEM, offset, 0, 0, 0, window, 0],
        )
    };
    let mut expected = vec![6, 0xb0, 5, 0xa0, 0, 58];
    expected.extend([1; 32]);
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .tx = Some(tx);
    // A retry is queued after the first transmission but before a late ACK.
    for reply in [ack(4, 58, 32), ack(5, 59, 32)] {
        s.r.gip(1, FIRST, false, &first)?;
        s.wifi_packet(&mut packet(FIRST, 0x1188, &reply), Instant::now())?;
        assert_eq!(s.r.io.frames.borrow().last().unwrap()[26..], first);
        assert!(s.r.peers[&1].pending.borrow().is_empty());
    }
    // A zero receive window acknowledges the retry and pauses the next fragment.
    s.r.gip(1, FIRST, false, &first)?;
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(5, 58, 0)), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0x1188, &ack(5, 58, 32)), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[26..], expected);
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    Ok(())
}

#[test]
fn delayed_poll_cannot_collect_multiple_copies_of_one_security_fragment() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.associate(1, FIRST)?;
    let fragment = gip::packet(6, SYSTEM | 0x10, 5, &[0; 50]);
    let next = gip::packet(6, SYSTEM | 0x10, 6, &[1; 14]);
    for _ in 0..MAX_PENDING + 1 {
        radio.gip(1, FIRST, false, &fragment)?;
    }
    radio.gip(1, FIRST, false, &next)?;
    let peer = radio.peers.get_mut(&1).unwrap();
    assert!(peer.tx_failure.get().is_none());
    assert_eq!(peer.pending.borrow().len(), 2);
    for message in [&fragment, &next] {
        peer.respond(&radio.io, Instant::now(), false, false)?;
        assert_eq!(&radio.io.frames.borrow().last().unwrap()[26..], message);
    }
    // A genuine GIP retry after transmission still goes through.
    radio.gip(1, FIRST, false, &fragment)?;
    assert_eq!(radio.peers[&1].pending.borrow().len(), 1);
    Ok(())
}

#[test]
fn a_saved_pad_retry_with_live_polls_can_adjust_before_confirmation() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![6],
        Recording {
            policy: RadioPolicy::CARD,
            ..Recording::default()
        },
    );
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    begin_pad_security(&mut s, 1, FIRST, 0x02d1)?;
    let before = Instant::now();
    let ms = Duration::from_millis;
    let at = before + ms(110);
    tick_security(&mut s, at)?;
    let deadline = s.clients.0[&1].endpoints[&0].auth_deadline;
    for i in 1..=40 {
        let now = at + ms(i * 8);
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        s.expire_wifi(now)?;
    }
    assert!(s.r.peers[&1].setup_recovery);
    assert!(s.r.io.single_attempt_nulls.get() > 0);
    assert_eq!(s.clients.0[&1].endpoints[&0].auth_deadline, deadline);
    assert!(!s.clients.0[&1].connected());
    Ok(())
}

#[test]
fn saved_initial_metadata_retry_can_prepare_the_next_attempt() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy: RadioPolicy::CARD,
            ..Recording::default()
        },
    );
    let at = Instant::now();
    let ms = Duration::from_millis;
    let mut s = Session::new(&mut radio, false, at, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), at)?;
    let identity = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &identity), at)?;
    for i in 1..=32 {
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at + ms(8 * i))?;
    }
    s.expire_wifi(at + ms(260))?;
    assert!(!s.r.peers[&1].setup_recovery);
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    let timer = ep.request.as_mut().unwrap();
    assert!(matches!(timer.tick(at + ms(600)), gip::Retry::Send));
    s.expire_wifi(at + ms(600))?;
    assert!(!s.r.peers[&1].setup_recovery, "stale poll");
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at + ms(608))?;
    s.expire_wifi(at + ms(608))?;
    assert!(s.r.peers[&1].setup_recovery);
    assert!(!s.clients.0[&1].connected());
    s.remove(1, "metadata timeout")?;
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), at + ms(3000))?;
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at + ms(3008))?;
    assert!(s.r.peers[&1].setup_recovery);
    assert!(s.r.setup_retry.is_empty());
    Ok(())
}

#[test]
fn measured_late_completions_can_align_before_confirmation_retry() -> io::Result<()> {
    for (delay, early) in [(3, false), (5, true)] {
        let mut radio = Wifi::new(
            AP,
            vec![161],
            Recording {
                policy: RadioPolicy::CARD,
                ..Recording::default()
            },
        );
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
        let ms = Duration::from_millis;
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        for i in 1..=32 {
            let at = now + ms(i * 8);
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
            if let Some(null) = s.r.io.frames.take().last().filter(|f| f[0] == 0xc8) {
                let mut status = vec![0, 0, 11, 0, 0, 0x80, 2, 0, 0, 0, 0];
                status.extend_from_slice(null);
                s.wifi_packet(&mut status, at + ms(delay))?;
            }
        }
        let at = now + ms(262);
        s.expire_wifi(at)?;
        assert!(!s.r.peers[&1].setup_recovery);
        let link = Link::key_installed(3, at);
        s.clients.0.get_mut(&1).unwrap().link = link;
        s.r.install_key(1, &[7; 16], 1)?;
        s.expire_wifi(at)?;
        assert_eq!(s.r.peers[&1].setup_recovery, early);
        assert!(s.clients.0[&1].link == link);
        assert!(!s.clients.0[&1].connected());
    }
    Ok(())
}
