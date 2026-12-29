// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Exercise the real protected request timer and Wi-Fi wake queue together.
use super::*;

type Sim<'a> = Session<'a, Wifi<Recording>>;

fn tick(s: &mut Sim<'_>, now: Instant) -> io::Result<()> {
    let route = crate::session::Route {
        id: 1,
        index: 0,
        transmit: &|data, delivery| s.r.submit_gip(1, FIRST, true, data, delivery),
    };
    let client = s.clients.0.get_mut(&1).unwrap();
    client
        .endpoints
        .get_mut(&0)
        .unwrap()
        .tick(&route, &mut s.trigger_test, now, true)
}

fn wake(s: &mut Sim<'_>, at: Instant) -> io::Result<()> {
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at)?;
    s.expire_wifi(at)?;
    Ok(())
}

fn sent(s: &Sim<'_>, last: &mut u64) -> io::Result<Vec<Vec<u8>>> {
    let key = ccmp::Key::new(&[9; 16], 1)?;
    let mut commands = vec![];
    for mut frame in s.r.io.frames.take() {
        if frame[0] == 0xc8 {
            continue;
        }
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        let (pn, data) = key.open(header, body).unwrap();
        assert!(pn.value > *last);
        *last = pn.value;
        commands.push(data.to_vec());
    }
    Ok(commands)
}

#[test]
fn idle_identify_preserves_every_normal_retry_then_waits_for_verified_metadata() -> io::Result<()> {
    // First poll of each round, in us from encryption reply submission.
    // The first two rows use original One captures (C2, A1). Remaining
    // wakes and payloads are simulated. The slim rows model a pad needing
    // the third START and an idle-only pad missing the initial Identify.
    for (receiver_id, channel, rounds) in [
        ("02e6", 1, &[99, 508_316][..]),
        ("02e6", 36, &[136, 506_246, 1_013_283]),
        ("02fe", 1, &[0, 504_000, 1_008_000, 1_512_000]),
        ("02fe", 1, &[0, 504_000, 1_008_000, 1_512_000, 2_016_000]),
    ] {
        let mut radio = Wifi::new(
            AP,
            vec![channel],
            Recording {
                policy: receiver(receiver_id).receiver_policy(42, 42)?,
                ..Recording::default()
            },
        );
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let (pid, firmware, bytes, input_len, fragments) = if receiver_id == "02e6" {
            (0x02d1, [1, 1, 279, 2], 186, 14, 4)
        } else {
            (0x02e3, [2, 3, 2388, 0], 286, 29, 5)
        };
        let identity = hello(0, 0x045e, pid, firmware);
        let blob = metadata::example(
            "Windows.Xbox.Input.Gamepad",
            &vec![0; bytes - 137],
            &[],
            &[(0x20, input_len, 0x10), (9, 9, 8)],
            (firmware[0], firmware[1]),
            &[],
        );
        assert_eq!(blob.len(), bytes);
        let identify = gip::packet(4, SYSTEM, 2, &blob);
        begin_discovery_for(&mut s, 1, FIRST, 9, 1, &identity, &identify)?;
        s.r.io.frames.take();
        let mut last = 0;
        let start = Instant::now();
        let mut now = start;
        for (round, &us) in rounds.iter().enumerate() {
            now = start + Duration::from_micros(us);
            if round != 0 {
                tick(&mut s, now)?;
            }
            let idle = round == 0 || round == 4;
            let expected = if idle { 3 } else { 4 };
            assert_eq!(
                s.r.peers[&1].pending.borrow().len(),
                expected,
                "round {round}"
            );
            // Leave the backup queued when the first Identify succeeds.
            // Otherwise spend both copies and let another poll arrive.
            let responding = round + 1 == rounds.len();
            let count = if responding {
                expected - 1
            } else {
                expected + 1
            };
            for _ in 0..count {
                wake(&mut s, now)?;
                now += Duration::from_millis(8);
            }
            let commands = sent(&s, &mut last)?;
            assert!(matches!(&commands[0][..], [5, SYSTEM, _, 1, 1]));
            let ids = if idle {
                &commands[1..]
            } else {
                assert!(matches!(&commands[1][..], [5, SYSTEM, _, 1, 0]));
                &commands[2..]
            };
            assert_eq!(ids.len(), if responding { 1 } else { 2 });
            assert!(ids.iter().all(|c| matches!(&c[..], [4, SYSTEM, _, 0])));
            assert!(!s.clients.0[&1].connected());
        }

        let mut tx = gip::Reliable::start(4, SYSTEM, 5, blob, now)?;
        for pn in 1..=fragments {
            s.wifi_packet(&mut encrypted(FIRST, 9, pn, tx.packet()), now)?;
            let replies = sent(&s, &mut last)?;
            assert_eq!(replies.len(), 1);
            let ack = &replies[0];
            assert!(matches!(&ack[..], [1, SYSTEM, _, 9, 0, 4, ..]));
            assert_eq!(
                tx.acknowledge(ack[2], &ack[4..], now),
                if pn == fragments {
                    gip::TxAck::CompleteFragment
                } else {
                    gip::TxAck::Send
                }
            );
            assert!(s.r.peers[&1].pending.borrow().is_empty());
            assert!(!s.clients.0[&1].connected());
            now += Duration::from_millis(8);
        }
        s.wifi_packet(&mut encrypted(FIRST, 9, fragments + 1, tx.packet()), now)?;
        let queued = s.r.peers[&1].pending.borrow().len();
        for _ in 0..queued {
            now += Duration::from_millis(8);
            wake(&mut s, now)?;
        }
        let commands = sent(&s, &mut last)?;
        assert!(matches!(&commands[0][..], [5, SYSTEM, _, 1, 0]));
        let input = gip::packet(0x20, 0, 1, &vec![0; usize::from(input_len)]);
        s.wifi_packet(
            &mut encrypted(FIRST, 9, fragments + 2, &input),
            now + Duration::from_millis(8),
        )?;
        assert!(s.clients.0[&1].input_ready());
    }
    Ok(())
}

#[test]
fn idle_identify_needs_a_live_empty_poll_and_no_metadata_response() -> io::Result<()> {
    use crate::session::Retirement;
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Case {
        Silent,
        Duplicate,
        Busy,
        DriverQueued,
        Rejected,
        Fragment,
        VersionTwo,
        Arcade,
        NoReply,
    }
    use Case::*;
    for case in [
        Silent,
        Duplicate,
        Busy,
        DriverQueued,
        Rejected,
        Fragment,
        VersionTwo,
        Arcade,
        NoReply,
    ] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let blob = if case == Arcade {
            metadata::example(
                "Microsoft.Xbox.Input.ArcadeStick",
                &[],
                &[],
                &[(0x20, 22, 0x10), (10, 1, 8), (0x21, 4, 0x10)],
                (1, 1),
                &[],
            )
        } else {
            metadata::gamepad_example((1, 1), 14, false)
        };
        let layout = metadata::profile(&blob, (0x045e, 0x02d1), (1, 1))
            .unwrap()
            .layout;
        assert_eq!(
            layout,
            if case == Arcade {
                metadata::Layout::Arcade
            } else {
                metadata::Layout::Gamepad
            }
        );
        let version = if case == VersionTwo { 2 } else { 1 };
        begin_discovery_for(
            &mut s,
            1,
            FIRST,
            9,
            version,
            &hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]),
            &gip::packet(4, SYSTEM, 2, &blob),
        )?;
        if case != Busy {
            drain(&mut s, 1)?;
        }
        // Jump to expiry with no time left for an ordinary retry.
        s.clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap()
            .request = Some(expired_request());
        if case == DriverQueued {
            s.r.peers.get_mut(&1).unwrap().delivery = ControllerDelivery::DriverUapsd;
        }
        let now = Instant::now();
        match case {
            Silent => (),
            Duplicate => s.wifi_packet(&mut packet(FIRST, 0x19c8, &[1, 0]), now)?,
            Busy => {
                s.r.io.error.set(Some(nix::libc::ENOBUFS));
                wake(&mut s, now)?;
                assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
            }
            _ => wake(&mut s, now)?,
        }
        if matches!(case, Rejected | Fragment) {
            let data = if case == Rejected {
                gip::packet(4, SYSTEM, 9, &[0])
            } else {
                vec![4, 0xf0, 5, 2, 0xba, 1, 1, 2]
            };
            s.wifi_packet(&mut encrypted(FIRST, 9, 1, &data), now)?;
            drain(&mut s, 1)?;
            poll(&mut s, FIRST)?;
        }
        tick(&mut s, now)?;
        match case {
            Rejected => assert!(matches!(
                s.clients.0[&1].retirement(),
                Some(Retirement::RejectedMetadata(_))
            )),
            Fragment => {
                // Let the in-progress fragment use its existing ACK window.
                assert!(s.clients.0[&1].retirement().is_none());
                tick(&mut s, now + Duration::from_millis(1100))?;
            }
            NoReply => {
                assert_eq!(s.r.peers[&1].pending.borrow().len(), 3);
                drain(&mut s, 1)?;
                poll(&mut s, FIRST)?;
                tick(&mut s, now + Duration::from_millis(499))?;
                assert!(s.clients.0[&1].retirement().is_none());
                tick(&mut s, now + Duration::from_millis(500))?;
            }
            _ => (),
        }
        if case == VersionTwo {
            assert!(matches!(
                s.clients.0[&1].retirement(),
                Some(Retirement::Capabilities)
            ));
        } else if case != Rejected {
            assert!(
                matches!(s.clients.0[&1].retirement(), Some(Retirement::Metadata)),
                "{case:?}"
            );
        }
        assert!(!s.clients.0[&1].input_ready());
        s.retire(1, s.clients.0[&1].retirement().unwrap())?;
        assert!(s.clients.0.is_empty() && s.r.peers.is_empty());
    }
    Ok(())
}
