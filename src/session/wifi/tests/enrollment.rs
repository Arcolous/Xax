// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn saved_profile_reconnect_stays_closed_and_preserves_original_records() -> io::Result<()> {
    use std::fs;
    let mut salt = [0u8; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-wifi-{}", crate::hex(&salt)));
    let native = [0x62, 0x45, 0xbd, 4, 5, 6];
    let other = [0x62, 0x45, 0xbd, 3, 2, 1];
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    let now = Instant::now();
    let save = |addr| -> io::Result<()> {
        let mut bonds = Bonds::load(&dir, addr)?;
        bonds.invite(FIRST, now);
        assert!(bonds.authorize(FIRST, bond, now)?);
        Ok(())
    };
    assert!(!saved::has_saved(&dir)?);
    assert!(!dir.exists());
    assert_eq!(saved::automatic(&dir, native)?, native);
    save(native)?;
    assert!(saved::has_saved(&dir)?);
    assert_eq!(saved::automatic(&dir, native)?, native);
    assert!(saved::select(&dir, native).is_err());
    save(AP)?;
    assert!(saved::automatic(&dir, native).is_err());
    let file = dir.join(crate::hex(&AP));
    let before = fs::read(&file)?;
    let mac = saved::select(&dir, native)?;
    let bonds = Bonds::load(&dir, mac)?;
    assert_eq!(mac, AP);
    let mut radio = Wifi::new(mac, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, now, bonds);
    s.read_only = true;
    for command in ["paired", "test-triggers"] {
        let mut reply = Vec::new();
        s.adapter_command(command, now, &mut reply)?;
        assert!(reply.starts_with(b"OK "), "{command}");
    }
    for command in [
        "pair",
        "pair --wait",
        "unpair 7e0203040506",
        "rename 7e0203040506 pad",
        "rumble 7e0203040506 off",
    ] {
        let mut reply = Vec::new();
        s.adapter_command(command, now, &mut reply)?;
        assert!(reply.starts_with(b"ERR "));
    }
    for mut frame in [
        packet(FIRST, 0x70, &[0x70, 1, 1]),
        packet(SECOND, 0x40, &[]),
        packet(SECOND, 0, &[0; 14]),
    ] {
        s.wifi_packet(&mut frame, now)?;
    }
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), now)?;
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    assert_eq!(s.r.io.frames.borrow()[0][0], 0x50);
    assert_eq!(&s.r.io.frames.borrow()[1][24..], wire::ASSOC_RESPONSE);
    assert!(s.pair.opened_at.is_none());
    assert!(s.bonds.authorize(FIRST, bond, now)?);
    let mut wrong = bond;
    wrong.fingerprint[1] ^= 1;
    assert!(!s.bonds.authorize(FIRST, wrong, now)?);
    assert!(!s.bonds.authorize(SECOND, bond, now)?);
    assert_eq!(fs::read(file)?, before);
    save(other)?;
    assert!(saved::select(&dir, native).is_err());
    drop(s);
    Bonds::load(&dir, native)?.forget(FIRST)?;
    assert!(saved::automatic(&dir, native).is_err());
    Bonds::load(&dir, other)?.forget(FIRST)?;
    assert_eq!(saved::automatic(&dir, native)?, AP);
    Bonds::load(&dir, AP)?.forget(FIRST)?;
    assert!(saved::automatic(&dir, native).is_err());
    save(native)?;
    assert_eq!(saved::automatic(&dir, native)?, native);
    fs::write(dir.join(crate::hex(&AP)), b"malformed")?;
    assert!(saved::automatic(&dir, native).is_err());
    fs::remove_dir_all(dir)
}

#[test]
fn enrollment_and_saved_reconnect_verify_finished_and_require_fresh_keys() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(None, crate::trust::Issuer::Microsoft, case, Miss::None)?;
    }
    Ok(())
}

#[test]
fn missed_pairing_reply_then_fresh_enrollment_and_encrypted_reconnect() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(None, crate::trust::Issuer::Microsoft, case, Miss::Pairing)?;
    }
    Ok(())
}

#[test]
fn missed_pairing_replies_on_original_xbox_one_then_v1_enrollment_and_reconnect() -> io::Result<()>
{
    let original = (
        0x02d1,
        1,
        1,
        14,
        metadata::gamepad_example((1, 1), 14, false),
    );
    enrollment(
        None,
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::Pairing,
    )?;
    enrollment(
        None,
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::AllPairing,
    )?;
    enrollment(
        None,
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::PowerOn,
    )?;
    enrollment(
        None,
        crate::trust::Issuer::Microsoft,
        original,
        Miss::Station,
    )?;
    Ok(())
}

#[test]
fn missed_encryption_reply_during_v2_enrollment_and_saved_reconnect() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(
            None,
            crate::trust::Issuer::Microsoft,
            case,
            Miss::Encryption,
        )?;
    }
    Ok(())
}

#[test]
fn first_use_requires_consent_and_encryption_then_recognizes_the_same_key() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(None, crate::trust::Issuer::Unknown, case, Miss::None)?;
    }
    Ok(())
}

#[derive(PartialEq)]
enum Miss {
    Diagnostic,
    IntelFirstReply,
    None,
    Pairing,
    AllPairing,
    Station,
    PowerOn,
    PollStall,
    GenericPollStall,
    HostReplies,
    Encryption,
}

fn enrollment(
    shared_plan: Option<(u8, bool)>,
    issuer: crate::trust::Issuer,
    (product, major, minor, length, descriptor): GamepadCase,
    miss: Miss,
) -> io::Result<[Vec<Evidence>; 2]> {
    use crate::security::synthetic::prepare_with_issuer;
    let mut trials = [Vec::new(), Vec::new()];
    use openssl::{
        ec::{EcGroup, EcKey},
        nid::Nid,
    };
    use std::fs;

    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let identity = EcKey::generate(&group)?;
    let original = (product == 0x02d1)
        .then(|| crate::trust::tests::v1_device(issuer))
        .transpose()?;
    let firmware = if original.is_some() {
        [major, minor, 279, 2]
    } else {
        [major, minor, 0, 0]
    };
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-wifi-{}", crate::hex(&salt)));
    let intel = matches!(miss, Miss::IntelFirstReply | Miss::PollStall);
    let poll_stall = matches!(miss, Miss::PollStall | Miss::GenericPollStall);
    // A second controller can be new to an already populated profile.
    let saved = Bonds::fixture([SECOND]).credential(SECOND).unwrap();
    if miss == Miss::IntelFirstReply {
        let mut bonds = Bonds::load(&dir, AP)?;
        let now = Instant::now();
        bonds.invite(SECOND, now);
        assert!(bonds.authorize(SECOND, saved, now)?);
    }
    let identify = gip::packet(4, SYSTEM, 2, &descriptor);
    let mut previous: Option<Vec<u8>> = None;
    let other_card = [0x62, 1, 2, 3, 4, 5];
    for reconnect in [false, true] {
        let mac = saved::automatic(&dir, AP)?;
        if reconnect {
            assert_eq!(saved::select(&dir, other_card)?, mac);
        }
        // Exercise both bands used in the failed hardware trials.
        let channel = shared_plan.map(|(ch, _)| ch).unwrap_or(match miss {
            Miss::AllPairing => 6,
            Miss::IntelFirstReply | Miss::PollStall => 161,
            _ => 36,
        });
        let mut radio = Wifi::new(mac, vec![channel], Recording::default());
        // Acknowledging the temporary power-on hint releases it before
        // association. The controller still needs its own U-APSD queue
        // both on enrollment and after a restart with the saved profile.
        let tx = TxCapabilities {
            basic_rates: [true; 2],
            new_station: intel
                || poll_stall
                || matches!(miss, Miss::Station | Miss::PowerOn | Miss::HostReplies),
            ap_uapsd: intel || matches!(miss, Miss::PowerOn | Miss::HostReplies),
            ..TxCapabilities::default()
        };
        if let Some((_, go)) = shared_plan {
            radio.shared = true;
            radio.io.policy = hardware::Device::default().card_policy(tx);
            radio.adaptive = Some(adaptive::Adaptive::new(Mode::Share, tx, go, false, None));
        } else if matches!(miss, Miss::GenericPollStall | Miss::HostReplies) {
            radio.io.policy = hardware::Device::default().card_policy(tx);
            radio.adaptive = Some(adaptive::Adaptive::new(
                Mode::Dedicated(None),
                tx,
                false,
                false,
                None,
            ));
        } else if intel {
            radio.io.policy = intel_43f0().card_policy(tx);
        } else if tx.ap_uapsd {
            radio.io.policy = intel_card().card_policy(tx);
        }
        let mode = if shared_plan.is_some() {
            Mode::Share
        } else {
            Mode::Dedicated(Some(channel))
        };
        radio.pairing_support = pairing::Support::select(mode, tx);
        let bonds = Bonds::load(&dir, mac)?;
        radio.diagnostic = intel || miss == Miss::Diagnostic;
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
        if shared_plan.is_some() {
            s.passive = Some(Default::default());
        }
        if !reconnect {
            let mut reply = Vec::new();
            s.adapter_command("pair", Instant::now(), &mut reply)?;
            assert!(reply.starts_with(b"OK "));
            if miss == Miss::PowerOn {
                s.wifi_packet(&mut power_on_request(FIRST), Instant::now())?;
                assert_eq!(s.r.stations.hint, Some(FIRST));
                assert!(s.r.io.frames.borrow().is_empty());
                assert!(!s.bonds.admits(FIRST, Instant::now()));
            }
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
            if matches!(miss, Miss::PowerOn | Miss::IntelFirstReply) {
                assert_eq!(s.r.stations.hint, Some(FIRST));
                assert_eq!(
                    *s.r.io.frames.borrow(),
                    [wire::frame(0x70, mac, FIRST, &wire::PAIR_RESPONSE)]
                );
                s.wifi_packet(&mut pairing_status(FIRST, 0, true), Instant::now())?;
                assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
                assert_eq!(s.pair.retry_beacon, None);
                assert_eq!(s.r.delivery.sent, 1);
                assert!(!s.bonds.paired().contains_key(&FIRST));
            }
            if matches!(
                miss,
                Miss::Diagnostic
                    | Miss::Pairing
                    | Miss::AllPairing
                    | Miss::Station
                    | Miss::PollStall
                    | Miss::GenericPollStall
            ) {
                s.wifi_packet(&mut pairing_status(FIRST, 14, false), Instant::now())?;
                assert_eq!(s.r.io.monitor_retries.get(), 1);
                if poll_stall {
                    s.wifi_packet(&mut pairing_status(FIRST, 15, false), Instant::now())?;
                    assert!(s.pair.restart_seconds(Instant::now()).is_some());
                    assert_eq!(s.r.stations.hint, Some(FIRST));
                } else if matches!(miss, Miss::AllPairing | Miss::Station) {
                    s.wifi_packet(&mut pairing_status(FIRST, 15, false), Instant::now())?;
                    let prepared = miss == Miss::Station;
                    assert_eq!(s.r.stations.hint, prepared.then_some(FIRST));
                    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
                    s.wifi_packet(&mut pairing_status(FIRST, 16, prepared), Instant::now())?;
                    assert_eq!(s.r.delivery.missed, if prepared { 2 } else { 3 });
                    assert!(s.r.stations.hint.is_none());
                } else {
                    s.wifi_packet(&mut pairing_status(FIRST, 15, true), Instant::now())?;
                }
                assert!(s.bonds.paired().is_empty());
                assert!(s.clients.0.is_empty());
                assert_eq!(s.pair.retry_beacon.is_some(), poll_stall);
            }
        }
        let needs_queue = reconnect && miss == Miss::HostReplies;
        if needs_queue {
            use adaptive::Tx;
            for expected in [Tx::Fixed, Tx::Fixed, Tx::DriverRate] {
                adaptation::stall_before_hello(&mut s, FIRST, expected, 260)?;
                s.wifi_packet(&mut packet(FIRST, 0xa0, &[1, 0]), Instant::now())?;
                assert!(s.r.peers.is_empty());
            }
            let guard = interface::Guard::default();
            s.confirm_channel(&guard);
            let failed = guard.observations.lock().unwrap();
            assert_eq!(failed.len(), 3);
            assert!(
                failed
                    .iter()
                    .all(|o| o.outcome == adaptive::Outcome::Failed)
            );
        }
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        if needs_queue {
            // The simulated pad only hears driver-managed replies. Require
            // an admitted station and a real wake before sending Hello.
            assert_eq!(s.r.peers[&1].tx, Some(adaptive::Tx::Uapsd));
            assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
            let before = s.r.io.frames.borrow().len();
            poll(&mut s, FIRST)?;
            assert_eq!(s.r.io.frames.borrow().len(), before);
        }
        if poll_stall && !reconnect {
            let association = s.clients.0[&1].last_association;
            for i in 1..=252 {
                s.wifi_packet(
                    &mut packet(FIRST, 0x11c8, &[1, 0]),
                    association + Duration::from_millis(8 * i),
                )?;
            }
            assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
            s.expire_wifi(association + Duration::from_millis(2070))?;
            assert!(s.r.peers.is_empty() && s.bonds.paired().is_empty());
            assert_eq!(s.r.stations.hint, Some(FIRST));
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
            assert_eq!(s.r.delivery.sent, 3);
            s.wifi_packet(&mut pairing_status(FIRST, 16, true), Instant::now())?;
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
            assert!(s.bonds.paired().is_empty());
        }
        let extended = original.is_none() && issuer == crate::trust::Issuer::Microsoft;
        for data in [hello(0, 0x045e, product, firmware), identify.clone()] {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
            drain(&mut s, 1)?;
        }
        let mut active = packet(FIRST, 0x1188, &gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]));
        if extended && reconnect {
            // With the sticks moving, queued status can follow the report
            // on the second Xbox destination. Clear input is never trusted.
            let early = gip::packet(0x20, 0, 4, &vec![1; usize::from(length)]);
            s.wifi_packet(&mut packet(FIRST, 0x1188, &early), Instant::now())?;
            let ep = &s.clients.0[&1].endpoints[&0];
            assert!(ep.security.is_none() && !ep.input_seen && ep.pad.is_none());
            active[8 + 16] &= !2;
        }
        s.wifi_packet(&mut active, Instant::now())?;
        drain(&mut s, 1)?;
        // Use the existing synthetic device for certificate exchange, then
        // route its Finished proof and all protected reports through Wi-Fi.
        let ep = s
            .clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap();
        ep.record_input = true;
        let auth = ep.security.take().unwrap();
        let (exchange, finish, key) = if let Some(device) = &original {
            let frames = s.r.io.frames.borrow();
            let (host, rest) = gip::Frame::decode(&frames.last().unwrap()[26..]).unwrap();
            assert!(rest.is_empty() && host.command == 6);
            crate::security::tests::prepare_v1(auth, host.payload, issuer, device)?
        } else {
            prepare_with_issuer(auth, &identity, issuer)?
        };
        ep.security = Some(exchange);
        let proof = gip::packet(6, SYSTEM, 10, &finish);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &proof), Instant::now())?;
        assert!(s.clients.0[&1].approval.is_none());
        poll(&mut s, FIRST)?;
        let complete = s.r.io.frames.borrow().last().unwrap().clone();
        assert_eq!(&complete[..2], [0x88, 2]);
        assert_eq!(&complete[26..28], [6, SYSTEM]);
        assert_eq!(&complete[30..], [1, 0]);
        s.wifi_packet(
            &mut packet(FIRST, 0x70, &wire::ENCRYPT_CONFIRM),
            Instant::now(),
        )?;
        if miss == Miss::Encryption {
            // During reconnect, allow the pad to poll away all of the
            // initial encrypted commands before Linux reports the loss.
            if reconnect {
                drain(&mut s, 1)?;
            }
            miss_then_ack(&mut s, FIRST)?;
            if reconnect {
                let ep = s
                    .clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                ep.request = Some(gip::RequestTimer::new(
                    Instant::now() - Duration::from_millis(500),
                ));
                s.tick()?;
                assert!(!s.r.peers[&1].pending.borrow().is_empty());
            }
        }
        drain(&mut s, 1)?;
        assert!(s.clients.0[&1].approval.is_none());
        if issuer == crate::trust::Issuer::Unknown && !reconnect {
            assert!(s.bonds.paired().is_empty());
            let mut tampered = protected(FIRST, &key, 1, &identify);
            *tampered.last_mut().unwrap() ^= 1;
            s.wifi_packet(&mut tampered, Instant::now())?;
            s.wifi_packet(&mut packet(FIRST, 0x1188, &identify), Instant::now())?;
            assert!(s.clients.0[&1].approval.is_none());
        }
        if let Some(mut stale) = previous.take() {
            s.wifi_packet(&mut stale, Instant::now())?;
            assert!(s.clients.0[&1].awaiting_discovery());
        }
        let reply = if extended {
            capabilities_reply()
        } else {
            identify.clone()
        };
        previous = Some(protected(FIRST, &key, 1, &reply));
        s.wifi_packet(&mut protected(FIRST, &key, 1, &reply), Instant::now())?;
        drain(&mut s, 1)?;
        assert_eq!(s.snapshot(Instant::now()).connected, 0);
        if extended {
            assert!(s.clients.0[&1].endpoints[&0].pad.is_none());
            assert!(s.clients.0[&1].endpoints[&0].start_request.is_some());
            let active = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
            s.wifi_packet(&mut protected(FIRST, &key, 2, &active), Instant::now())?;
            drain(&mut s, 1)?;
            let view = s.snapshot(Instant::now());
            assert_eq!(view.connected, 1);
            assert!(s.clients.0[&1].gamepad_ready());
            assert!(!s.clients.0[&1].input_ready());
            assert_eq!(s.pair.last_paired == Some(FIRST), !reconnect);
        }
        let mut report = vec![0; usize::from(length)];
        report[0] = 0x10;
        let input = gip::packet(0x20, 0, 4, &report);
        if issuer == crate::trust::Issuer::Unknown && !reconnect {
            let snapshot = s.snapshot(Instant::now());
            let device = &snapshot.devices[0];
            assert!(device.encrypted);
            assert_eq!(device.state, status::State::AwaitingApproval);
            let prompt = device.approval.as_ref().unwrap();
            assert_eq!(prompt.kind, status::Permission::Device);
            let code = &prompt.request;
            s.wifi_packet(&mut protected(FIRST, &key, 2, &input), Instant::now())?;
            assert!(s.clients.0[&1].endpoints[&0].pad.is_none());
            assert!(s.bonds.paired().is_empty());
            assert!(s.decide("bad", true, Instant::now()).is_err());
            let mut response = Vec::new();
            s.adapter_command(&format!("approve {code}"), Instant::now(), &mut response)?;
            assert!(response.starts_with(b"OK "));
            assert!(s.decide(code, true, Instant::now()).is_err());
            assert!(s.bonds.paired()[&FIRST].chatpad.is_none());
            drain(&mut s, 1)?;
            // The input discarded while awaiting approval cannot be replayed.
            s.wifi_packet(&mut protected(FIRST, &key, 2, &input), Instant::now())?;
            assert!(!s.clients.0[&1].input_ready());
        }
        assert_eq!(s.bonds.paired()[&FIRST].bond.issuer, issuer);
        assert!(s.clients.0[&1].approval.is_none());
        if !extended {
            let active = gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0]);
            s.wifi_packet(&mut protected(FIRST, &key, 3, &active), Instant::now())?;
            assert!(s.clients.0[&1].gamepad_ready());
            assert!(!s.clients.0[&1].input_ready());
        }
        s.wifi_packet(&mut protected(FIRST, &key, 4, &input), Instant::now())?;
        if s.r.diagnostic {
            use diagnose::tests::Goal;
            assert_eq!(s.r.target, Some(FIRST));
            let start = Instant::now();
            let goal = if reconnect {
                Goal::Reconnect
            } else {
                Goal::Pair
            };
            let mut advance = diagnose::tests::progress(start, goal);
            assert!(!advance(&mut s, start));
            // Move, release, poll at rest, move again and release. No
            // fabricated delivery counters or clock jumps between phases.
            for tick in 1..=284 {
                let now = start + Duration::from_millis(tick * 100);
                let mut frame = if (123..=242).contains(&tick) {
                    packet(FIRST, 0x11c8, &[1, 0])
                } else {
                    report.fill(0);
                    if tick != 122 && tick != 284 {
                        report[7] = if tick % 2 == 0 { 80 } else { 176 };
                    }
                    let input = gip::packet(0x20, 0, (tick % 255 + 1) as u8, &report);
                    protected(FIRST, &key, 4 + tick, &input)
                };
                s.wifi_packet(&mut frame, now)?;
                s.expire_wifi(now)?;
                assert_eq!(advance(&mut s, now), tick == 284);
            }
            trials[usize::from(reconnect)] = diagnose::tests::drain_events()?;
        }
        if let Some((ch, go)) = shared_plan {
            let guard = interface::Guard::default();
            s.confirm_channel(&guard);
            assert!(s.r.shared && s.passive.is_some());
            assert_eq!(s.r.scan, [ch]);
            assert!(s.r.io.changes.borrow().is_empty());
            let obs = guard.observations.lock().unwrap();
            assert_eq!(obs.len(), 1);
            assert_eq!(obs[0].profile.go, go);
            assert_eq!(obs[0].profile.channel, ch);
            if needs_queue {
                assert_eq!(obs[0].profile.tx, adaptive::Tx::Uapsd);
                assert!(matches!(obs[0].outcome, adaptive::Outcome::Input(_)));
            }
        }
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 1);
        assert_eq!(
            view.devices[0].authentication,
            Some(if original.is_some() { 1 } else { 2 })
        );
        assert_eq!(view.pairing_feedback.is_none(), reconnect);
        assert_eq!(
            s.r.stations.owned.contains_key(&FIRST),
            miss == Miss::PowerOn || needs_queue
        );
        if reconnect {
            let mut reply = Vec::new();
            s.adapter_command("unpair 1", Instant::now(), &mut reply)?;
            assert_eq!(reply, b"OK Unpaired 7e0203040506");
            assert!(s.r.peers.is_empty());
            if miss == Miss::IntelFirstReply {
                assert!(s.bonds.credential(SECOND) == Some(saved));
                assert!(s.r.io.stations.borrow().is_empty());
                s.bonds.forget(SECOND)?;
            }
        }
    }
    // A restart after the last unpair keeps the profile writable and closed.
    assert!(saved::select(&dir, other_card).is_err());
    for card in [AP, other_card] {
        let mac = saved::automatic(&dir, card)?;
        assert_eq!(mac, AP);
        let mut radio = Wifi::new(mac, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::load(&dir, mac)?);
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        assert!(s.r.peers.is_empty());
        s.adapter_command("pair", Instant::now(), Vec::new())?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
        assert!(s.bonds.invited(FIRST, Instant::now()));
    }
    fs::remove_dir_all(dir)?;
    Ok(trials)
}

#[test]
fn intel_first_reply_pairs_a_second_controller_and_preserves_the_other_record() -> io::Result<()> {
    diagnose::tests::enrollment(diagnose::tests::Scenario::IntelFirstReply, || {
        enrollment(
            None,
            crate::trust::Issuer::Microsoft,
            (
                0x02d1,
                1,
                1,
                14,
                metadata::gamepad_example((1, 1), 14, false),
            ),
            Miss::IntelFirstReply,
        )
    })
}

#[test]
fn original_pad_completes_first_pairing_after_poll_recovery_then_reconnects_normally()
-> io::Result<()> {
    diagnose::tests::enrollment(diagnose::tests::Scenario::IntelRecovery, || {
        enrollment(
            None,
            crate::trust::Issuer::Microsoft,
            (
                0x02d1,
                1,
                1,
                14,
                metadata::gamepad_example((1, 1), 14, false),
            ),
            Miss::PollStall,
        )
    })
}

#[test]
#[ignore = "requires local One S and Elite Series 2 metadata excerpts"]
fn recorded_v2_guided_motion_idle_and_return_on_pairing_and_reconnect() -> io::Result<()> {
    for case in crate::session::tests::recorded_v2_gamepads()? {
        diagnose::tests::enrollment(diagnose::tests::Scenario::ExtendedGamepad, || {
            enrollment(
                None,
                crate::trust::Issuer::Microsoft,
                case,
                Miss::Diagnostic,
            )
        })?;
    }
    Ok(())
}

#[test]
fn guided_pairing_and_reconnect_make_one_replayable_submission() -> io::Result<()> {
    diagnose::tests::enrollment(diagnose::tests::Scenario::ExtendedGamepad, || {
        enrollment(
            None,
            crate::trust::Issuer::Microsoft,
            v2_gamepads().into_iter().next().unwrap(),
            Miss::Diagnostic,
        )
    })
}

#[test]
fn guided_first_pairing_distinguishes_failed_stages_without_any_saved_controller() -> io::Result<()>
{
    use diagnose::tests::Finding::*;
    for expected in [
        NoSyncRequest,
        DiscoveryOnly,
        NoReplySubmitted,
        ReplyNotAcknowledged,
        DeliveryUnknown,
        NoAssociationAfterAck,
        NoPoll,
        NoHello,
    ] {
        diagnose::tests::first_pair_failure(expected, || {
            let mut radio = Wifi::new(AP, vec![36], Recording::default());
            radio.diagnostic = true;
            let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
            s.start_pairing(Instant::now())?;
            if expected == NoSyncRequest {
                return Ok(());
            }
            s.wifi_packet(&mut power_on_request(FIRST), Instant::now())?;
            assert!(!s.bonds.admits(FIRST, Instant::now()));
            if expected == DiscoveryOnly {
                return Ok(());
            }
            if expected == NoReplySubmitted {
                s.r.io.error.set(Some(nix::libc::EBUSY));
            }
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
            if !matches!(expected, DeliveryUnknown | NoReplySubmitted) {
                s.wifi_packet(
                    &mut pairing_status(FIRST, 1, expected != ReplyNotAcknowledged),
                    Instant::now(),
                )?;
            }
            if matches!(expected, NoPoll | NoHello) {
                s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
                if expected == NoHello {
                    poll(&mut s, FIRST)?;
                    diagnose::mark(diagnose::Evidence::Polls {
                        count: s.r.peers[&1].polls,
                    });
                }
            }
            assert!(s.bonds.paired().is_empty());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn guided_pairing_keeps_the_existing_first_use_approval_requirement() -> io::Result<()> {
    diagnose::tests::enrollment(diagnose::tests::Scenario::Generic, || {
        enrollment(
            None,
            crate::trust::Issuer::Unknown,
            v2_gamepads().into_iter().next().unwrap(),
            Miss::Diagnostic,
        )
    })
}

#[test]
fn generic_poll_recovery_enrolls_and_reconnects_every_gamepad() -> io::Result<()> {
    let original = (
        0x02d1,
        1,
        1,
        14,
        metadata::gamepad_example((1, 1), 14, false),
    );
    for case in std::iter::once(original).chain(v2_gamepads()) {
        for miss in [Miss::GenericPollStall, Miss::HostReplies] {
            enrollment(None, crate::trust::Issuer::Microsoft, case.clone(), miss)?;
        }
        for channel in [6, 36, 161] {
            for go in [false, true] {
                for miss in [Miss::None, Miss::GenericPollStall, Miss::HostReplies] {
                    enrollment(
                        Some((channel, go)),
                        crate::trust::Issuer::Microsoft,
                        case.clone(),
                        miss,
                    )?;
                }
            }
        }
    }
    Ok(())
}
