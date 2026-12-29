// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn xbox_queued_data_uses_the_same_receiver_and_replay_checks() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.r.io.frames.borrow_mut().clear();
    // Address 1 stays local. Only uplink QoS data uses the second
    // destination seen on the One S and Elite Series 2.
    for kind in [0, 0x70, 0x11c8, 0x0288] {
        let mut other = packet(FIRST, kind, &[0; 14]);
        other[8 + 16] &= !2;
        assert!(matches!(
            frames::parse(&mut other, AP, RadioPolicy::REFERENCE.monitor),
            Err(Rejection::Address)
        ));
    }
    for index in [4, 17, 21] {
        let mut other = packet(FIRST, 0x1188, &[0; 14]);
        other[8 + 16] &= !2;
        other[8 + index] ^= 2;
        assert!(matches!(
            frames::parse(&mut other, AP, RadioPolicy::REFERENCE.monitor),
            Err(Rejection::Address)
        ));
    }
    let request = gip::packet(gip::KEEPALIVE, SYSTEM | gip::ACME, 17, &[0]);
    let mut queued = queued_request(FIRST, 1, 3, 17)?;
    let mut changed = queued.clone();
    changed[8 + 16] |= 2;
    s.wifi_packet(&mut changed, Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut queued, Instant::now())?;
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.r.io.frames.borrow_mut().clear();
    poll(&mut s, FIRST)?;
    let mut frames = s.r.io.frames.take();
    assert_eq!(frames.len(), 1);
    let (header, body) = frames[0].split_first_chunk_mut::<26>().unwrap();
    let (_, ack) = ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap();
    assert_eq!(ack, [1, SYSTEM, 17, 9, 0, 0x1f, SYSTEM, 1, 0, 0, 0, 0, 0]);
    s.wifi_packet(&mut encrypted(FIRST, 1, 3, &request), Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
    Ok(())
}

#[test]
fn monitor_rejections_have_one_reason_and_do_not_advance_the_session() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![36, 44],
        Recording {
            policy: RadioPolicy::CARD,
            ..Recording::default()
        },
    );
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    let poll = packet(FIRST, 0x01c8, &[1, 0]);
    let mut old = vec![0, 0, 12, 0, 8, 0, 0, 0, 0x64, 0x14, 0, 0];
    old.extend_from_slice(&poll[8..]);
    let mut foreign = poll.clone();
    foreign[12] ^= 1;
    let mut aggregate = packet(FIRST, 0x0188, &[]);
    aggregate[8 + 24] = 0x80;
    let mut padded = vec![0, 0, 9, 0, 2, 0, 0, 0, 0x20];
    padded.extend_from_slice(&packet(FIRST, 0x0188, &[0])[8..]);
    let bad = [
        (vec![0; 4], Rejection::Radiotap),
        (vec![0, 0, 9, 0, 2, 0, 0, 0, 0x40], Rejection::BadFcs),
        (vec![0, 0, 10, 0, 0, 128, 0, 0, 8, 0], Rejection::TxFlags),
        (vec![0, 0, 10, 0, 0, 128, 0, 0, 0, 0], Rejection::TxCopy),
        (poll[..30].to_vec(), Rejection::ShortFrame),
        (foreign, Rejection::Address),
        (packet(FIRST, 0x05c8, &[1, 0]), Rejection::FrameControl),
        (packet(FIRST, 0x0108, &[]), Rejection::Unsupported),
        (packet(FIRST, 0x01c8, &[0]), Rejection::PollLength),
        (aggregate, Rejection::Aggregated),
        (padded, Rejection::Padding),
        (old, Rejection::OldChannel),
        (poll.clone(), Rejection::UnknownPeer),
    ];
    for (mut data, reason) in bad {
        s.wifi_packet(&mut data, now)?;
        assert_eq!(s.r.io.rejections.take(), [reason]);
    }
    assert!(s.r.peers.is_empty());
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    s.wifi_packet(&mut encrypted(FIRST, 1, 1, &[]), now)?;
    s.wifi_packet(&mut poll.clone(), now)?;
    s.wifi_packet(&mut packet(FIRST, 0x09c8, &[1, 0]), now)?;
    s.wifi_packet(&mut packet(FIRST, 0x0188, &[]), now)?;
    s.wifi_packet(&mut packet(FIRST, 0x0988, &[]), now)?;
    assert_eq!(s.r.peers[&1].polls, 1);
    assert_eq!(
        s.r.io.rejections.take(),
        [
            Rejection::NoKey,
            Rejection::RepeatPoll,
            Rejection::RepeatSetup
        ]
    );
    Ok(())
}

#[test]
fn rejected_data_does_not_prevent_subsequent_authenticated_input() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, RadioPolicy::REFERENCE] {
        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 2, 3, &input), Instant::now())?;
        s.wifi_packet(&mut packet(FIRST, 0x0188, &input), Instant::now())?;
        let expected = [Rejection::InvalidProtected, Rejection::UnexpectedClear];
        assert_eq!(
            s.r.io.rejections.take(),
            if policy.diagnostics {
                &expected[..]
            } else {
                &[]
            }
        );
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
        s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    }
    Ok(())
}

#[test]
fn generic_tx_status_walks_aligned_fields_and_rejects_ambiguous_reports() {
    let mut frame = wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE);
    frame[22..24].copy_from_slice(&(31u16 << 4).to_le_bytes());
    frame.extend([0; 4]); // FCS
    let mut rt = [0u8; 48];
    rt[2] = 48;
    rt[4..8].copy_from_slice(&0x8003_bfffu32.to_le_bytes());
    // Two presence words, padding to TSFT, flags, rate, channel, FHSS,
    // signal/noise, quality, attenuation, power and antenna information.
    rt[12..24].fill(0xff);
    rt[24] = 0x10;
    rt[25] = 12;
    rt[26..28].copy_from_slice(&5180u16.to_le_bytes());
    rt[32] = (-57i8) as u8;
    rt[44..48].copy_from_slice(&[4, 0, 9, 7]);
    let mut data = [&rt[..], &frame].concat();
    assert!(frames::parse(&mut data, AP, MonitorLayout::Reference).is_err());
    let parsed = frames::parse(&mut data, AP, MonitorLayout::Extended).unwrap();
    assert_eq!(
        (parsed.peer, parsed.signal, parsed.mhz),
        (FIRST, None, None)
    );
    let Kind::Sent(Reply::Pairing(tx), true) = parsed.kind else {
        panic!("missing aligned delivery status");
    };
    assert_eq!(
        (tx.sequence, tx.rate_500kbps, tx.retries),
        (31, Some(12), Some(7))
    );
    for n in 0..rt.len() {
        let mut short = [&rt[..n], &frame].concat();
        short[2] = n as u8;
        assert!(
            frames::parse(&mut short, AP, MonitorLayout::Extended).is_err(),
            "length {n}"
        );
    }
    for (index, bit) in [
        (5, 0x40), // RX_FLAGS as well as TX_FLAGS
        (7, 0x20),
        (7, 0x40),
        (8, 1),     // namespace or additional field set
        (24, 0x40), // BADFCS
        (44, 8),
        (44, 16),
        (44, 32),
        (45, 1), // no ACK, injection or unknown
        (48 + 10, 1),
        (48 + 16, 1),
        (48 + 24, 1), // foreign or wrong response
    ] {
        let mut bad = data.clone();
        bad[index] ^= bit;
        assert!(
            frames::parse(&mut bad, AP, MonitorLayout::Extended).is_err(),
            "{index} {bit}"
        );
    }
    // A TX copy addressed like an incoming controller data cannot be input.
    let poll = packet(FIRST, 0x01c8, &[0, 0]);
    let mut copy = [&rt[..], &poll[8..], &[0; 4]].concat();
    assert!(frames::parse(&mut copy, AP, MonitorLayout::Extended).is_err());
}

#[test]
fn generic_ht_vht_and_he_metadata_preserve_tx_outcomes_and_protected_input() -> io::Result<()> {
    // Synthetic MCS, VHT and HE fields come after TX_FLAGS and DATA_RETRIES.
    // None supplies the legacy RATE byte. Keep all three outside the MPDU.
    for (field, tail) in [
        (19, &[7, 0, 6][..]),
        (21, &[0, 0, 0, 0, 0x61, 0, 0, 0, 0, 0, 0, 0]),
        (23, &[0, 0, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0]),
    ] {
        let capture = |bits: u32, fields: &[u8], frame: &[u8]| {
            let mut data = vec![0; 8];
            data[4..8].copy_from_slice(&(bits | (1 << field)).to_le_bytes());
            data.extend(fields);
            if field != 19 && !data.len().is_multiple_of(2) {
                data.push(0x30);
            }
            data.extend(tail);
            data[2] = data.len() as u8;
            data.extend(frame);
            data.extend([0; 4]);
            data
        };
        let reply = wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE);
        for failure in [0, 1] {
            // FLAGS, ANTENNA, TX_FLAGS, DATA_RETRIES.
            let mut data = capture(0x28802, &[0x10, 1, failure, 0, 3], &reply);
            assert!(frames::parse(&mut data, AP, MonitorLayout::Reference).is_err());
            let Kind::Sent(Reply::Pairing(tx), ack) =
                frames::parse(&mut data, AP, MonitorLayout::Extended)
                    .unwrap()
                    .kind
            else {
                panic!("missing pairing report")
            };
            assert_eq!(
                (tx.rate_500kbps, tx.retries, ack),
                (None, Some(3), failure == 0)
            );
            data[10] |= 0x20;
            assert!(frames::parse(&mut data, AP, MonitorLayout::Extended).is_err());
        }

        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                policy: RadioPolicy::CARD,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        let mut frame = encrypted(FIRST, 1, 3, &input);
        frame.splice(8 + 26..8 + 26, [0x55, 0xaa]);
        // FLAGS, alignment, CHANNEL, signal, ANTENNA, RX_FLAGS. The
        // two bytes of DATA_PAD are outside the authenticated payload.
        let mut data = capture(
            0x482a,
            &[0x30, 0, 0x3c, 0x14, 0, 0, 205, 1, 0, 0],
            &frame[8..],
        );
        let parsed = frames::parse(&mut data, AP, MonitorLayout::Extended).unwrap();
        assert_eq!((parsed.mhz, parsed.signal), (Some(5180), Some(-51)));
        let mut bad = data.clone();
        bad[8] ^= 0x20;
        s.wifi_packet(&mut bad, Instant::now())?;
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 1);
        for _ in 0..2 {
            s.wifi_packet(&mut data.clone(), Instant::now())?;
        }
        assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    }
    Ok(())
}

#[test]
fn generic_tx_alignment_skips_odd_padding_and_preserves_failure() {
    let frame = wire::frame(0x70, AP, FIRST, &wire::ENCRYPT_CONFIRM);
    // Antenna number, nonzero padding byte and aligned TX_FLAGS.
    let rt = [0, 0, 12, 0, 0, 0x88, 0, 0, 1, 0x30, 1, 0];
    let mut data = [&rt[..], &frame].concat();
    assert!(matches!(
        frames::parse(&mut data, AP, MonitorLayout::Extended)
            .unwrap()
            .kind,
        Kind::Sent(Reply::Encryption, false)
    ));
    assert!(frames::parse(&mut data, AP, MonitorLayout::Reference).is_err());
}

#[test]
fn encryption_feedback_accepts_only_slim_failed_confirm_with_exact_usb_padding() {
    let layout = MonitorLayout::SlimReceiver;
    let mut failed = encryption_status(FIRST, false);
    failed.extend([0; 4]);
    assert!(matches!(
        frames::parse(&mut failed, AP, layout).unwrap().kind,
        Kind::Sent(Reply::PaddedEncryptionFailure, false)
    ));
    // Keep the shared nl80211 decoder exact and all other layouts unchanged.
    assert!(frames::tx_reply(&failed[11..], AP, false).is_none());
    for other in [MonitorLayout::Reference, MonitorLayout::Extended] {
        assert!(matches!(
            frames::parse(&mut failed, AP, other),
            Err(Rejection::TxCopy)
        ));
    }
    for n in [1, 2, 3, 5, 8] {
        let mut copy = encryption_status(FIRST, false);
        copy.extend(vec![0; n]);
        assert!(frames::parse(&mut copy, AP, layout).is_err());
    }
    // ACK, NOACK, subtype, protection, addresses, fragment, body and each pad byte.
    for (index, mask) in [
        (8, 1),
        (8, 8),
        (11, 0x60),
        (12, 0x40),
        (15, 1),
        (21, 1),
        (27, 1),
        (33, 1),
        (35, 1),
        (39, 1),
        (40, 1),
        (41, 1),
        (42, 1),
    ] {
        let mut bad = failed.clone();
        bad[index] ^= mask;
        assert!(frames::parse(&mut bad, AP, layout).is_err(), "{index}");
    }
    for (kind, body) in [
        (0x70, &wire::PAIR_RESPONSE[..]),
        (0x10, &wire::ASSOC_RESPONSE[..]),
        (0x0288, &[6, 0, 4, 0x20, 1, 0][..]),
    ] {
        let mut copy = failed[..11].to_vec();
        copy.extend(wire::frame(kind, AP, FIRST, body));
        copy.extend([0; 4]);
        assert!(frames::parse(&mut copy, AP, layout).is_err());
    }
    let mut rx = packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM);
    rx.extend([0; 4]);
    assert!(frames::parse(&mut rx, AP, layout).is_err());
    let mut extended = vec![0, 0, 12, 0, 0, 0x88, 0, 0, 1, 0, 1, 0];
    extended.extend(&failed[11..]);
    assert!(frames::parse(&mut extended, AP, layout).is_err());
}

#[test]
fn metadata_tx_status_never_reaches_the_input_handler() {
    for flags in [0x02, 0x22] {
        for no_ack in [0, 1] {
            let mut data = vec![0, 0, 11, 0, 0, 128, 2, 0, no_ack, 0, 0];
            data.extend(wire::frame(
                0x88 | ((flags as u16) << 8),
                AP,
                FIRST,
                &[0x10, 0, 4, 0x20, 1, 0],
            ));
            let frame = frames::parse(&mut data, AP, MonitorLayout::Reference).unwrap();
            assert_eq!(frame.peer, FIRST);
            assert!(
                matches!(frame.kind, Kind::Sent(Reply::Metadata { sequence: 0, request: 1 }, ack) if ack == (no_ack == 0))
            );
            for i in [12, 21, 27, 37, 38, 40] {
                let mut bad = data.clone();
                bad[i] ^= 1;
                assert!(frames::parse(&mut bad, AP, MonitorLayout::Reference).is_err());
            }
        }
    }
}

#[test]
fn generic_and_reference_cards_submit_the_same_bytes_across_backpressure() -> io::Result<()> {
    let plain = gip::packet(5, SYSTEM, 1, &[0]);
    let protected = gip::packet(5, SYSTEM, 2, &[1]);
    let mut expected_plain = wire::frame(0x0288, AP, FIRST, &[6, 0]);
    expected_plain[2] = 160;
    expected_plain.extend(&plain);
    let mut expected_protected = wire::frame(0x4288, AP, FIRST, &[6, 0]);
    expected_protected[2] = 160;
    let header = *expected_protected.first_chunk().unwrap();
    ccmp::Key::new(&[9; 16], 7)?.seal(&header, &protected, &mut expected_protected)?;
    expected_protected[22] = 16;
    let mut expected_null = wire::frame(0x02c8, AP, FIRST, &[0, 0]);
    expected_null[2] = 100;
    expected_null[22] = 32;

    for policy in [RadioPolicy::REFERENCE, RadioPolicy::CARD] {
        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        radio.associate(1, FIRST)?;
        radio.io.frames.borrow_mut().clear();
        let now = Instant::now();
        radio.gip(1, FIRST, false, &plain)?;
        radio.received(1, now, &[])?;
        assert!(radio.io.last_setup.get());
        radio.install_key(1, &[9; 16], 7)?;
        let station = radio.peers.get_mut(&1).unwrap();
        station.setup = false;
        station.next_empty = Some(now);
        radio.gip(1, FIRST, true, &protected)?;
        radio.io.error.set(Some(nix::libc::ENOBUFS));
        radio.received(1, now, &[])?;
        assert_eq!(radio.peers[&1].sequence.get(), 16);
        assert_eq!(radio.peers[&1].pending.borrow().len(), 1);
        radio.received(1, now, &[])?;
        assert!(!radio.io.last_setup.get());
        radio.received(1, now, &[])?;
        radio.received(1, now + EMPTY_INTERVAL - Duration::from_micros(1), &[])?;
        let frames = radio.io.frames.borrow();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0], expected_plain);
        assert_eq!(frames[1], expected_protected);
        assert_eq!(frames[2], expected_null);
    }
    Ok(())
}

#[test]
fn padded_identify_needs_explicit_flags_exact_layout_and_matching_request() -> io::Result<()> {
    let mut radio = Wifi::new(
        AP,
        vec![36],
        Recording {
            policy: RadioPolicy::CARD,
            ..Recording::default()
        },
    );
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 7, &[]))?;
    poll(&mut s, FIRST)?;
    let frame = s.r.io.frames.borrow().last().unwrap().clone();
    // TSFT after an extended presence word, FLAGS, RATE, TX_FLAGS,
    // DATA_RETRIES. Include nonzero alignment bytes and a trailing FCS.
    let mut data = vec![0; 29];
    data[2] = 29;
    data[4..8].copy_from_slice(&0x8002_8007u32.to_le_bytes());
    data[24..29].copy_from_slice(&[0x30, 12, 0, 0, 2]);
    data.extend(&frame[..26]);
    data.extend([0xab, 0xcd]);
    data.extend(&frame[26..]);
    data.extend([1, 2, 3, 4]);
    assert!(frames::parse(&mut data, AP, MonitorLayout::Reference).is_err());
    for index in [
        24,
        26,
        29 + 1,
        29 + 4,
        29 + 10,
        29 + 16,
        29 + 22,
        29 + 24,
        29 + 25,
        29 + 28,
        29 + 29,
        29 + 31,
    ] {
        let mut bad = data.clone();
        bad[index] ^= if index == 24 {
            0x20
        } else if index == 26 {
            0x10
        } else {
            1
        };
        assert!(
            frames::parse(&mut bad, AP, MonitorLayout::Extended).is_err(),
            "index {index}"
        );
    }
    for n in 0..data.len() {
        assert!(frames::parse(&mut data[..n], AP, MonitorLayout::Extended).is_err());
    }
    let mut extra = data.clone();
    extra.push(0);
    assert!(frames::parse(&mut extra, AP, MonitorLayout::Extended).is_err());
    for i in [26, 29 + 23, 29 + 30] {
        // failed, stale sequence, other request
        let mut unrelated = data.clone();
        unrelated[i] ^= 1;
        s.wifi_packet(&mut unrelated, Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    }
    s.wifi_packet(&mut data, Instant::now())?;
    assert!(s.r.peers[&1].pending.borrow().is_empty());
    assert_eq!(s.r.peers[&1].polls, 1);
    Ok(())
}

#[test]
fn only_generic_cards_accept_additional_identify_status_layouts() -> io::Result<()> {
    for policy in [RadioPolicy::REFERENCE, RadioPolicy::CARD] {
        let mut radio = Wifi::new(
            AP,
            vec![36],
            Recording {
                policy,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 1, &[]))?;
        poll(&mut s, FIRST)?;
        // Empty extension word, RATE, alignment, TX flags, DATA_RETRIES.
        let mut status = vec![0, 0, 17, 0, 4, 128, 2, 128, 0, 0, 0, 0, 12, 0, 0, 0, 2];
        status.extend_from_slice(s.r.io.frames.borrow().last().unwrap());
        let mut wrong = status.clone();
        wrong[17 + 28] ^= 1;
        s.wifi_packet(&mut wrong, Instant::now())?;
        assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
        s.wifi_packet(&mut status, Instant::now())?;
        assert_eq!(
            s.r.peers[&1].pending.borrow().is_empty(),
            policy.monitor == MonitorLayout::Extended
        );
        assert_eq!(s.r.peers[&1].polls, 1);
    }
    Ok(())
}

#[test]
fn extended_radiotap_preserves_channel_signal_and_protected_input() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    radio.io.policy = RadioPolicy::CARD;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let input = gip::packet(0x20, 0, 2, &[0; 14]);
    let frame = encrypted(FIRST, 1, 3, &input);
    let mut packet = vec![0; 512];
    packet[2..4].copy_from_slice(&512u16.to_le_bytes());
    // Channel and dBm antenna signal after two presence words.
    packet[4..8].copy_from_slice(&0x8000_0028u32.to_le_bytes());
    packet[12..14].copy_from_slice(&5180u16.to_le_bytes());
    packet[16] = (-54i8) as u8;
    packet.extend_from_slice(&frame[8..]);
    let parsed = frames::parse(&mut packet, AP, MonitorLayout::Reference).unwrap();
    assert_eq!((parsed.mhz, parsed.signal), (Some(5180), Some(-54)));
    for n in [8, 255, 511, 512, 535] {
        assert!(frames::parse(&mut packet[..n], AP, MonitorLayout::Reference).is_err());
    }
    for _ in 0..2 {
        s.wifi_packet(&mut packet.clone(), Instant::now())?;
    }
    // The second copy still has the same packet number.
    assert_eq!(s.clients.0[&1].wireless(Instant::now()).input_reports, 2);
    Ok(())
}

#[test]
fn radiotap_padding_signal_fcs_address_and_truncation() {
    let mut data = vec![0, 0, 10, 0, 0x22, 0, 0, 0, 0x30, (-48i8) as u8];
    data.extend(&packet(FIRST, 0x1188, &[0, 0, 1, 2, 3])[8..]);
    data.extend([0; 4]);
    let frame = frames::parse(&mut data, AP, MonitorLayout::Reference).unwrap();
    assert_eq!(frame.signal, Some(-48));
    assert!(matches!(frame.kind, Kind::Data(_, [1, 2, 3])));
    for n in 0..data.len() - 3 {
        assert!(frames::parse(&mut data[..n], AP, MonitorLayout::Reference).is_err());
    }
    for (index, xor) in [
        (0, 1),
        (2, 0xff),
        (7, 128),
        (8, 0x40),
        (11, 4),
        (14, 1),
        (20, 1),
        (26, 1),
        (32, 1),
        (34, 128),
    ] {
        let mut wrong = data.clone();
        wrong[index] ^= xor;
        assert!(
            frames::parse(&mut wrong, AP, MonitorLayout::Reference).is_err(),
            "{index}"
        );
    }
}

#[test]
fn polls_allow_exact_radiotap_padding_only_when_flagged() {
    let make = |flags, extra: &[u8]| {
        let mut v = vec![0, 0, 9, 0, 2, 0, 0, 0, flags];
        v.extend_from_slice(&packet(FIRST, 0x11c8, &[1, 0])[8..]);
        v.extend_from_slice(extra);
        v
    };
    let is_poll = |flags, extra: &[u8]| {
        matches!(
            frames::parse(&mut make(flags, extra), AP, MonitorLayout::Reference).map(|f| f.kind),
            Ok(Kind::Poll { tid: 1, .. })
        )
    };
    assert!(is_poll(0, &[]));
    assert!(is_poll(0x20, &[]));
    assert!(!is_poll(0, &[0, 0]));
    assert!(!is_poll(0x20, &[0, 0, 0]));
    assert!(is_poll(0x20, &[0, 0]));
    assert!(is_poll(0x30, &[0, 0, 1, 2, 3, 4]));
}
