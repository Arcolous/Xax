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
    assert_eq!(saved::automatic(&dir, native)?, native);
    save(native)?;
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
        enrollment(crate::trust::Issuer::Microsoft, case, Miss::None)?;
    }
    Ok(())
}

#[test]
fn missed_pairing_reply_then_fresh_enrollment_and_encrypted_reconnect() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Microsoft, case, Miss::Pairing)?;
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
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::Pairing,
    )?;
    enrollment(
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::AllPairing,
    )?;
    enrollment(
        crate::trust::Issuer::Microsoft,
        original.clone(),
        Miss::PowerOn,
    )?;
    enrollment(crate::trust::Issuer::Microsoft, original, Miss::Station)
}

#[test]
fn missed_encryption_reply_during_v2_enrollment_and_saved_reconnect() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Microsoft, case, Miss::Encryption)?;
    }
    Ok(())
}

#[test]
fn first_use_requires_consent_and_encryption_then_recognizes_the_same_key() -> io::Result<()> {
    for case in v2_gamepads() {
        enrollment(crate::trust::Issuer::Unknown, case, Miss::None)?;
    }
    Ok(())
}

#[derive(PartialEq)]
enum Miss {
    None,
    Pairing,
    AllPairing,
    Station,
    PowerOn,
    Encryption,
}

fn enrollment(
    issuer: crate::trust::Issuer,
    (product, major, minor, length, descriptor): GamepadCase,
    miss: Miss,
) -> io::Result<()> {
    use crate::security::synthetic::prepare_with_issuer;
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
    let identify = gip::packet(4, SYSTEM, 2, &descriptor);
    let mut previous: Option<Vec<u8>> = None;
    let other_card = [0x62, 1, 2, 3, 4, 5];
    for reconnect in [false, true] {
        let mac = saved::automatic(&dir, AP)?;
        if reconnect {
            assert_eq!(saved::select(&dir, other_card)?, mac);
        }
        // Exercise both bands used in the failed hardware trials.
        let channel = if miss == Miss::AllPairing { 6 } else { 36 };
        let mut radio = Wifi::new(mac, vec![channel], Recording::default());
        // Acknowledging the temporary power-on hint releases it before
        // association. The controller still needs its own U-APSD queue
        // both on enrollment and after a restart with the saved profile.
        let tx = TxCapabilities {
            basic_rates: [true; 2],
            new_station: matches!(miss, Miss::Station | Miss::PowerOn),
            ap_uapsd: miss == Miss::PowerOn,
        };
        if miss == Miss::PowerOn {
            radio.io.policy = intel_card().card_policy(tx);
        }
        radio.pairing_support = pairing::Support::select(Mode::Dedicated(Some(channel)), tx);
        let bonds = Bonds::load(&dir, mac)?;
        let mut s = Session::new(&mut radio, false, Instant::now(), bonds);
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
            if miss == Miss::PowerOn {
                assert_eq!(s.r.stations.hint, Some(FIRST));
                assert_eq!(
                    *s.r.io.frames.borrow(),
                    [wire::frame(0x70, mac, FIRST, &wire::PAIR_RESPONSE)]
                );
                s.wifi_packet(&mut pairing_status(FIRST, 0, true), Instant::now())?;
                assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
                assert_eq!(s.pair.retry_beacon, None);
                assert_eq!(s.r.delivery.sent, 1);
                assert!(s.bonds.paired().is_empty());
            }
            if matches!(miss, Miss::Pairing | Miss::AllPairing | Miss::Station) {
                s.wifi_packet(&mut pairing_status(FIRST, 14, false), Instant::now())?;
                assert_eq!(s.r.io.monitor_retries.get(), 1);
                if matches!(miss, Miss::AllPairing | Miss::Station) {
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
                assert!(s.pair.retry_beacon.is_none());
            }
        }
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        for data in [
            hello(0, 0x045e, product, firmware),
            identify.clone(),
            gip::packet(3, SYSTEM, 3, &[0x80]),
        ] {
            s.wifi_packet(&mut packet(FIRST, 0x1188, &data), Instant::now())?;
            drain(&mut s, 1)?;
        }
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
            assert!(s.clients.0[&1].awaiting_metadata());
        }
        previous = Some(protected(FIRST, &key, 1, &identify));
        s.wifi_packet(&mut protected(FIRST, &key, 1, &identify), Instant::now())?;
        drain(&mut s, 1)?;
        assert_eq!(s.snapshot(Instant::now()).connected, 0);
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
        s.wifi_packet(&mut protected(FIRST, &key, 3, &input), Instant::now())?;
        let view = s.snapshot(Instant::now());
        assert_eq!(view.connected, 1);
        assert_eq!(
            view.devices[0].authentication,
            Some(if original.is_some() { 1 } else { 2 })
        );
        assert_eq!(view.pairing_feedback.is_none(), reconnect);
        assert_eq!(
            s.r.stations.owned.contains_key(&FIRST),
            miss == Miss::PowerOn
        );
        if reconnect {
            let mut reply = Vec::new();
            s.adapter_command("unpair 1", Instant::now(), &mut reply)?;
            assert_eq!(reply, b"OK Unpaired 7e0203040506");
            assert!(s.r.peers.is_empty());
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
    fs::remove_dir_all(dir)
}
