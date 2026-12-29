// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Protected input tests with in-memory v1 and v2 peers. Only the certificate
//! step uses a test trust anchor.
use super::{Exchange, LinkKey, Reply, prf, tests::client_data};
use crate::attestation::tests::{hello, public, signature};
use crate::{controls::Controls, gamepad, gip, metadata, wire};
use evdev::{AbsoluteAxisCode, AbsoluteAxisEvent, KeyCode, KeyEvent};
use openssl::{
    bn::BigNumContext,
    cipher::Cipher,
    cipher_ctx::CipherCtx,
    derive::Deriver,
    ec::{EcGroup, EcKey, EcPoint},
    nid::Nid,
    pkey::{PKey, Private},
    rand::rand_bytes,
    sha::sha256,
};
use std::io;
use zeroize::Zeroizing;

const ACK: &[u8] = &[0, 0xc1, 0, 1, 0, 0];

fn data(reply: Reply) -> Vec<u8> {
    let Reply::Data(packet) = reply else {
        panic!("expected a security message")
    };
    packet
}

fn request(packet: &[u8], command: u8, body_len: u16) {
    let [hi, lo] = (body_len + 4).to_be_bytes();
    assert_eq!(
        packet,
        [0, 0x42, 0, command, hi, lo, 0, 0, 0, 0, 0, 0, 0, 0]
    );
}

fn connect() -> io::Result<(LinkKey, LinkKey)> {
    let (host, _) = Exchange::begin()?;
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let identity = EcKey::generate(&group)?;
    let (mut host, finish, device_key) = prepare_v2(host, &identity)?;
    let Reply::Key(host_key) = host.receive(&finish)? else {
        panic!("missing host traffic key")
    };
    assert!(matches!(host.receive(&finish)?, Reply::Ignore));
    assert!(*host_key == *device_key, "peer traffic keys differ");
    Ok((host_key, device_key))
}

// Leave Device Finished for the caller so a session can process the proof
// through the normal GIP receive path and authorize the resulting credential.
pub(crate) fn prepare_v2(
    host: Exchange,
    identity: &EcKey<Private>,
) -> io::Result<(Exchange, Vec<u8>, LinkKey)> {
    prepare_with_issuer(host, identity, crate::trust::Issuer::Microsoft)
}

pub(crate) fn prepare_with_issuer(
    mut host: Exchange,
    identity: &EcKey<Private>,
    trust: crate::trust::Issuer,
) -> io::Result<(Exchange, Vec<u8>, LinkKey)> {
    request(&data(host.receive(ACK)?), 2, 80);
    let mut upgrade = client_data(2, 2, &[0; 80]);
    upgrade[3] = 0x22;
    let host_hello = data(host.receive(&upgrade)?);
    let host_nonce = &host_hello[10..42];
    let mut transcript = host_hello[6..host_hello.len() - 8].to_vec();

    request(&data(host.receive(ACK)?), 0x22, 172);
    // The unassigned issuer supplies no component list or Microsoft boot
    // digest. Its device key must still sign the exact bytes sent in Hello.
    let mut boot = match trust {
        crate::trust::Issuer::Microsoft => hello(0x44, 2),
        crate::trust::Issuer::Unknown => [0; 172],
    };
    rand_bytes(&mut boot[..32])?;
    let device_hello = client_data(0x22, 2, &boot);
    transcript.extend_from_slice(&device_hello[6..]);
    request(&data(host.receive(&device_hello)?), 0x23, 768);

    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let issuer = EcKey::generate(&group)?;
    let mut cert = [0; 768];
    cert[..8].copy_from_slice(b"IPCS\x01\x01\x01\x01");
    if trust == crate::trust::Issuer::Unknown {
        cert[7] = 0;
    }
    cert[12..76].copy_from_slice(&public(identity)?);
    let signed = signature(&issuer, &sha256(&cert[..192]))?;
    cert[192..256].copy_from_slice(&signed);
    let issued = client_data(0x23, 2, &cert);
    transcript.extend_from_slice(&issued[6..]);
    let next = match trust {
        crate::trust::Issuer::Microsoft => {
            let issuers = crate::trust::tests::v2_issuer(&public(&issuer)?)?;
            assert!(host.receive(&issued).is_err());
            assert!(host.fingerprint.is_none());
            let Reply::VerifiedCertificate(next) = host.receive_with_issuers(&issued, &issuers)?
            else {
                panic!("credential did not verify");
            };
            next
        }
        crate::trust::Issuer::Unknown => data(host.receive(&issued)?),
    };
    assert_eq!(host.issuer, trust);
    assert_eq!(host.fingerprint, Some(sha256(&public(identity)?)));
    request(&next, 0x24, 128);

    let ephemeral = EcKey::generate(&group)?;
    let mut device_key = public(&ephemeral)?;
    let challenge = sha256(&[device_key.as_slice(), host_nonce].concat());
    device_key.extend(signature(
        identity,
        &sha256(&[&boot[44..76], &challenge].concat()),
    )?);
    let signed_key = client_data(0x24, 2, &device_key);
    if trust == crate::trust::Issuer::Unknown {
        let mut forged = signed_key.clone();
        *forged.last_mut().unwrap() ^= 1;
        assert!(host.receive(&forged).is_err());
    }
    transcript.extend_from_slice(&signed_key[6..]);
    let Reply::VerifiedDeviceKey(host_key) = host.receive(&signed_key)? else {
        panic!("device key did not verify");
    };
    assert_eq!(&host_key[6..10], &[0x25, 2, 0, 64]);
    transcript.extend_from_slice(&host_key[6..host_key.len() - 8]);

    // Derive from the device private key and the host's actual wire response.
    // The simulated peer never reads the host's secret or transcript.
    let mut ctx = BigNumContext::new()?;
    let sec1 = [&[4][..], &host_key[10..74]].concat();
    let point = EcPoint::from_bytes(&group, &sec1, &mut ctx)?;
    let peer = PKey::from_ec_key(EcKey::from_public_key(&group, &point)?)?;
    let private = PKey::from_ec_key(ephemeral)?;
    let mut agree = Deriver::new(&private)?;
    agree.set_peer(&peer)?;
    let shared = Zeroizing::new(agree.derive_to_vec()?);
    let nonces = [host_nonce, &boot[..32]].concat();
    let master = prf::<48>(&sha256(&shared), b"Master Secret", &nonces)?;
    let host_finished = data(host.receive(ACK)?);
    assert_eq!(&host_finished[6..10], &[0x26, 2, 0, 32]);
    assert_eq!(
        &host_finished[10..42],
        &*prf::<32>(&*master, b"Host Finished", &sha256(&transcript))?
    );
    transcript.extend_from_slice(&host_finished[6..host_finished.len() - 8]);
    request(&data(host.receive(ACK)?), 0x27, 64);
    let mut finish = [0; 64];
    rand_bytes(&mut finish[32..])?;
    finish[..32].copy_from_slice(&*prf::<32>(
        &*master,
        b"Device Finished",
        &sha256(&transcript),
    )?);
    let mut forged = finish;
    forged[0] ^= 1;
    assert!(host.receive(&client_data(0x27, 2, &forged)).is_err());
    let finish = client_data(0x27, 2, &finish);
    let device_key = prf(
        &*master,
        b"EXPORTER DAWN data channel session key for controller",
        &nonces,
    )?;
    Ok((host, finish, device_key))
}

// Exercise a protected report after key export. Software CCM models the
// adapter's crypto; the MT76 descriptor feeds the normal USB receive parser.
fn protected_input(
    host: &LinkKey,
    device: &LinkKey,
    command: u8,
    sequence: u8,
    report: &[u8],
) -> io::Result<Vec<u8>> {
    let ap = wire::tests::AP;
    let packet = gip::packet(command, 0, sequence, report);
    let usb = protected_frame(host, device, ap, sequence, &packet)?;
    let Some(wire::Event::Gip(1, _, true, body, _, _)) = wire::decode(&usb, ap) else {
        panic!("expected protected GIP input")
    };
    let (frame, rest) = gip::Frame::decode(body).unwrap();
    assert!(rest.is_empty());
    assert_eq!((frame.command, frame.sequence), (command, sequence));
    Ok(frame.payload.to_vec())
}

pub(crate) fn protected_frame(
    host: &LinkKey,
    device: &LinkKey,
    ap: wire::Mac,
    sequence: u8,
    packet: &[u8],
) -> io::Result<Vec<u8>> {
    let station = [2; 6];
    let mut aad = vec![0x88, 0x41]; // Protected QoS Data, To DS, priority zero
    aad.extend(ap);
    aad.extend(station);
    aad.extend(ap);
    aad.extend([0; 4]); // masked sequence and QoS control
    let mut nonce = [0; 13];
    nonce[1..7].copy_from_slice(&station);
    nonce[12] = sequence;
    let mut tag = [0; 8];
    let cipher = Cipher::aes_128_ccm();
    let mut encrypt = CipherCtx::new()?;
    encrypt.encrypt_init(Some(cipher), None, None)?;
    encrypt.set_iv_length(nonce.len())?;
    encrypt.set_tag_length(tag.len())?;
    encrypt.encrypt_init(None, Some(&**device), Some(&nonce))?;
    encrypt.set_data_len(packet.len())?;
    encrypt.cipher_update(&aad, None)?;
    let mut ciphertext = Vec::new();
    encrypt.cipher_update_vec(packet, &mut ciphertext)?;
    encrypt.cipher_final_vec(&mut ciphertext)?;
    encrypt.tag(&mut tag)?;
    let decrypt = |tag: &[u8]| -> io::Result<Vec<u8>> {
        let mut ctx = CipherCtx::new()?;
        ctx.decrypt_init(Some(cipher), None, None)?;
        ctx.set_iv_length(nonce.len())?;
        ctx.set_tag(tag)?;
        ctx.decrypt_init(None, Some(&**host), Some(&nonce))?;
        ctx.set_data_len(ciphertext.len())?;
        ctx.cipher_update(&aad, None)?;
        let mut clear = Vec::new();
        ctx.cipher_update_vec(&ciphertext, &mut clear)?;
        Ok(clear)
    };
    let clear = decrypt(&tag)?;
    tag[0] ^= 1;
    assert!(decrypt(&tag).is_err());
    let mut usb = wire::tests::incoming(1, station, 0x4188, &clear, true);
    usb[40..46].copy_from_slice(&ap);
    usb[52..58].copy_from_slice(&ap); // Address 3 in the authenticated header
    assert!(wire::decode(&usb, ap).is_none());
    usb[6] |= 1; // MT76 reports successful hardware decryption
    Ok(usb)
}

struct GamepadCase {
    pid: u16,
    version: (u16, u16),
    length: usize,
    function_offset: Option<usize>,
    dli: bool,
}

impl GamepadCase {
    fn profile(&self) -> metadata::Profile {
        let bytes = if self.version.0 == 5 {
            metadata::series_example(self.version, self.dli)
        } else {
            metadata::gamepad_example(
                self.version,
                self.length as u16,
                self.function_offset.is_some(),
            )
        };
        metadata::profile(&bytes, (0x045e, self.pid), self.version).unwrap()
    }

    fn report(&self, pressed: bool) -> Vec<u8> {
        let mut report = vec![0; self.length];
        if pressed {
            // A and D-pad left. Both triggers and all four stick axes differ
            // so a swapped axis or byte order cannot satisfy the expectations.
            report[..14].copy_from_slice(&[
                0x10, 0x04, 0x84, 0x03, 0xfe, 0x01, 0x00, 0xb8, 0x34, 0x12, 0x67, 0x45, 0x11, 0x80,
            ]);
        }
        if let Some(offset) = self.function_offset {
            report[offset] = pressed.into();
        }
        if self.dli {
            report[self.length - 1] = 1; // timestamp must not hold Share on release
        }
        report
    }
}

fn gamepad_case(case: &GamepadCase, (host, device): (LinkKey, LinkKey)) -> io::Result<()> {
    let p = case.profile();
    assert_eq!(p.layout, metadata::Layout::Gamepad);
    assert!(p.security && p.guide && p.rumble);
    assert_eq!(
        (p.input_max, p.share, p.dli),
        (case.length, case.function_offset.is_some(), case.dli)
    );
    for (sequence, pressed) in [(1, true), (2, false)] {
        let clear = protected_input(&host, &device, 0x20, sequence, &case.report(pressed))?;
        let events = gamepad::report(p, 0x20, &clear).unwrap();
        assert!(events.contains(&*KeyEvent::new(KeyCode::BTN_SOUTH, pressed.into())));
        for (axis, active, resting) in [
            (AbsoluteAxisCode::ABS_X, -18432, 0),
            (AbsoluteAxisCode::ABS_Y, -4661, -1),
            (AbsoluteAxisCode::ABS_RX, 17767, 0),
            (AbsoluteAxisCode::ABS_RY, 32750, -1),
            (AbsoluteAxisCode::ABS_Z, 900, 0),
            (AbsoluteAxisCode::ABS_RZ, 510, 0),
            (AbsoluteAxisCode::ABS_HAT0X, -1, 0),
            (AbsoluteAxisCode::ABS_HAT0Y, 0, 0),
        ] {
            let value = if pressed { active } else { resting };
            assert!(
                events.contains(&*AbsoluteAxisEvent::new(axis, value)),
                "{axis:?}"
            );
        }
        assert_eq!(
            events.contains(&*KeyEvent::new(KeyCode::KEY_RECORD, pressed.into())),
            case.function_offset.is_some()
        );
    }
    Ok(())
}

// Model the observed report lengths without packaging controller metadata.
const ONE_S: GamepadCase = GamepadCase {
    pid: 0x02ea,
    version: (3, 1),
    length: 14,
    function_offset: None,
    dli: false,
};
const ELITE_2: GamepadCase = GamepadCase {
    pid: 0x0b00,
    version: (4, 8),
    length: 50,
    function_offset: Some(32),
    dli: false,
};
const SERIES_5_13: GamepadCase = GamepadCase {
    pid: 0x0b12,
    version: (5, 13),
    length: 44,
    function_offset: Some(18),
    dli: true,
};
const SERIES_5_23: GamepadCase = GamepadCase {
    version: (5, 23),
    ..SERIES_5_13
};

#[test]
fn synthetic_v1_original_elite() -> io::Result<()> {
    let case = GamepadCase {
        pid: 0x02e3,
        version: (2, 3),
        length: 29,
        function_offset: None,
        dli: false,
    };
    assert_eq!(case.profile().paddles, Some(metadata::Paddles::Original));
    gamepad_case(&case, super::tests::connect_v1()?)
}

#[test]
fn synthetic_v2_one_s() -> io::Result<()> {
    gamepad_case(&ONE_S, connect()?)
}
#[test]
fn synthetic_v2_elite_series_2() -> io::Result<()> {
    gamepad_case(&ELITE_2, connect()?)
}
#[test]
fn synthetic_v2_elite_paddles_and_profile_changes() -> io::Result<()> {
    // Exercise both inline layouts and the separate unmapped state report.
    for (version, length, command, offset) in [
        ((4, 8), 50, 0x20, 14),
        ((5, 10), 46, 0x20, 18),
        ((5, 11), 46, 0x0c, 14),
        ((5, 23), 47, 0x0c, 14),
    ] {
        let descriptor = metadata::example(
            "Windows.Xbox.Input.Gamepad",
            &[],
            &[],
            &[(0x20, length, 0x10), (0x0c, 17, 0x10), (0x4d, 64, 0x1a)],
            version,
            &[],
        );
        let profile = metadata::profile(&descriptor, (0x045e, ELITE_2.pid), version).unwrap();
        let (host, device) = connect()?;
        let mut data = vec![0; if command == 0x0c { 17 } else { length.into() }];
        data[0] = 0x10;
        let grips = [
            KeyCode(0x225),
            KeyCode(0x227),
            KeyCode(0x224),
            KeyCode(0x226),
        ];
        let axis = AbsoluteAxisCode(0x21);
        let mut pad = gamepad::Pad::recording(profile);
        assert_eq!(pad.profile_slot(), None);
        for (seq, (bits, slot, expected)) in [
            (1, 0, 1),
            (2, 0, 2),
            (4, 0, 4),
            (8, 0, 8),
            (0xff, 0, 15),
            (15, 1, 0),
            (15, 2, 0),
            (15, 3, 0),
            (15, 0, 15),
            (0, 255, 0),
            (15, 0, 15),
            (15, 4, 0),
            (15, 0, 15),
            (0, 0, 0),
        ]
        .into_iter()
        .enumerate()
        {
            data[offset] = bits;
            data[offset + 1] = slot;
            let clear = protected_input(&host, &device, command, seq as u8 + 1, &data)?;
            let previous = pad.profile_slot();
            assert!(pad.input(command, &clear)?);
            assert_eq!(
                pad.profile_slot(),
                if slot <= 3 { Some(slot) } else { previous }
            );
            let events = pad.take_events();
            for (bit, key) in grips.into_iter().enumerate() {
                assert!(events.contains(&*KeyEvent::new(key, (expected >> bit) & 1)));
            }
            if slot <= 3 {
                assert!(events.contains(&*AbsoluteAxisEvent::new(axis, slot.into())));
            } else {
                assert!(events.iter().all(|e| e.event_type() != evdev::EventType::ABSOLUTE || e.code() != axis.0));
            }
            if command == 0x0c {
                assert_eq!(events.len(), 4 + usize::from(slot <= 3));
                // Interleaved standard reports must not release held paddles.
                let main = gamepad::report(profile, 0x20, &vec![0; length.into()]).unwrap();
                assert!(
                    main.iter()
                        .all(|e| e.code() != axis.0 && !grips.contains(&KeyCode(e.code())))
                );
            } else {
                assert!(events.contains(&*KeyEvent::new(KeyCode::BTN_SOUTH, 1)));
                assert!(gamepad::report(profile, 0x0c, &[0; 17]).is_none());
            }
        }
        if command == 0x0c {
            for size in [0, 14, 16, 18, 46] {
                assert!(gamepad::report(profile, command, &vec![0; size]).is_none());
            }
        }
    }
    Ok(())
}

#[test]
fn synthetic_v2_series_5_13() -> io::Result<()> {
    gamepad_case(&SERIES_5_13, connect()?)
}
#[test]
fn synthetic_v2_documented_share_layout() -> io::Result<()> {
    gamepad_case(
        &GamepadCase {
            length: 32,
            function_offset: Some(14),
            dli: false,
            ..SERIES_5_23
        },
        connect()?,
    )
}
#[test]
fn synthetic_v2_series_5_23() -> io::Result<()> {
    gamepad_case(&SERIES_5_23, connect()?)
}

#[test]
fn synthetic_v2_two_controller_keys_are_isolated() -> io::Result<()> {
    let (host_a, device_a) = connect()?;
    let (host_b, device_b) = connect()?;
    let mut report = [0; 14];
    report[0] = 0x20;
    assert!(protected_input(&host_a, &device_b, 0x20, 1, &report).is_err());
    assert!(protected_input(&host_b, &device_a, 0x20, 1, &report).is_err());
    assert_eq!(
        protected_input(&host_b, &device_b, 0x20, 2, &report)?,
        report
    );
    Ok(())
}

#[test]
fn synthetic_v2_accessory_class_input() -> io::Result<()> {
    // Class examples exercise a hypothetical v2 primary, independently of
    // whether any specific retail wheel or stick uses this handshake.
    for (class, size, messages, config, offset, axis) in [
        (
            "Microsoft.Xbox.Input.Wheel",
            17,
            [(10, 3, 8), (0x21, 11, 16)],
            &[12, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0][..],
            2,
            AbsoluteAxisCode::ABS_WHEEL,
        ),
        (
            "Microsoft.Xbox.Input.FlightStick",
            43,
            [(0, 4, 0x20), (1, 6, 0x20)],
            &[6, 4, 2, 9][..],
            17,
            AbsoluteAxisCode::ABS_THROTTLE,
        ),
        (
            "Microsoft.Xbox.Input.ArcadeStick",
            22,
            [(10, 3, 8), (0x21, 4, 16)],
            &[16, 0, 0, 12][..],
            2,
            AbsoluteAxisCode::ABS_X,
        ),
    ] {
        let descriptor = metadata::class_example(
            class,
            &[],
            &[],
            &[&[(0x20, size, 16)][..], &messages].concat(),
        );
        let profile = metadata::profile(&descriptor, (0, 0), (1, 0)).unwrap();
        assert!(profile.security);
        let controls = Controls::parse(profile.layout, config).unwrap();
        let (host, device) = connect()?;
        let mut report = vec![0; usize::from(size)];
        report[offset..offset + 2].copy_from_slice(&1543u16.to_le_bytes());
        let clear = protected_input(&host, &device, 0x20, 1, &report)?;
        let mut events = gamepad::report(profile, 0x20, &clear).unwrap();
        controls
            .report(&clear, profile.big_endian, &mut events)
            .unwrap();
        assert!(
            events.contains(&*AbsoluteAxisEvent::new(axis, 1543)),
            "{class}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires writable /dev/uinput and evdev event access"]
fn linux_synthetic_v2_gamepads() -> io::Result<()> {
    for case in [ONE_S, ELITE_2, SERIES_5_13, SERIES_5_23] {
        let (major, minor) = case.version;
        let profile = case.profile();
        let mut pad = gamepad::Pad::create(
            1,
            "Xax v2 test controller",
            None,
            (0x045e, case.pid),
            major << 8 | minor,
            profile,
            None,
        )?;
        let mut evdev = gamepad::tests::reader(&mut pad)?;
        assert_eq!(evdev.input_id().product(), case.pid);
        assert!(
            evdev
                .supported_ff()
                .unwrap()
                .contains(evdev::FFEffectCode::FF_RUMBLE)
        );
        let (host, device) = connect()?;
        for (seq, down) in [(1, true), (2, false)] {
            assert!(pad.input(
                0x20,
                &protected_input(&host, &device, 0x20, seq, &case.report(down))?
            )?);
            let events: Vec<_> = evdev.fetch_events()?.collect();
            let expected = |key: KeyCode| {
                events.iter().any(|e| {
                    e.event_type() == evdev::EventType::KEY
                        && e.code() == key.0
                        && e.value() == i32::from(down)
                })
            };
            assert!(expected(KeyCode::BTN_SOUTH));
            if profile.share {
                assert!(expected(KeyCode::KEY_RECORD));
            }
        }
        // The three named gamepads use the four-motor GIP 0x09 report.
        let vibrate = [0, 15, 12, 34, 56, 78, 20, 0, 1];
        assert_eq!(pad.vibration(&vibrate), (9, vibrate.to_vec()));
        assert_eq!(
            pad.vibration(&gamepad::stop_rumble()),
            (9, vec![0, 15, 0, 0, 0, 0, 0, 0, 0])
        );
    }
    Ok(())
}
