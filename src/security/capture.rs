// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Opt-in Windows USB capture replays for Xbox One S and Elite Series 2 controllers.
use super::{Exchange, Reply, prf};
use crate::gip::{Frame, Identity, Receiver};
use crate::trust::fingerprint;
use crate::usb::tests::{slim_capture, usb_packets};
use crate::wire::{self, Event};
use openssl::sha::{Sha256, sha256};
use std::{env, fs, io, time::Instant};

// The digest pins the capture layout and packet numbers used below.
const ONE_S: [u8; 32] = [
    0x9c, 0xdb, 0x87, 0xa6, 0xd8, 0x63, 0x75, 0xab, 0x3a, 0x1c, 0xb9, 0x15, 0xec, 0x32, 0xc0, 0xaa,
    0xda, 0x83, 0xd0, 0x32, 0x9c, 0x2a, 0xd6, 0xfa, 0xf0, 0x51, 0x50, 0x05, 0x08, 0x22, 0x41, 0x20,
];

const ONE_S_ATTESTATION: &str = "de7fd88087db0a2a72835ab71cd322c04274830a9e5ddbaea5489b2b26908586";
const ELITE_ATTESTATION: &str = "2b4927fa5e6af8f10850a592a761f3fc3757adfee986e479d0ff669589bd6f43";

#[test]
#[ignore = "requires local handshake excerpts"]
fn recorded_v2_controllers_verify_with_the_pinned_issuer() -> io::Result<()> {
    use crate::attestation::Measurement;
    let issuer = &crate::trust::issuers()?.ipcs;
    let one = fs::read(".xax-local/fixtures/gip-v2/one-s-attestation.bin")?;
    let elite = fs::read(".xax-local/fixtures/gip-v2/elite-2-attestation.bin")?;
    assert_eq!(fingerprint(&one), ONE_S_ATTESTATION);
    assert_eq!(fingerprint(&elite), ELITE_ATTESTATION);
    for (record, other) in [(&one, &elite), (&elite, &one)] {
        let (nonce, body) = record.split_first_chunk::<32>().unwrap();
        let (hello, body) = body.split_first_chunk::<172>().unwrap();
        let (signed_record, device_key) = body.split_first_chunk::<256>().unwrap();
        let mut certificate = [0; 768];
        certificate[..256].copy_from_slice(signed_record);
        let credential = Measurement::hello(hello)?.credential(&certificate, issuer)?;
        assert_eq!(credential.issuer, crate::trust::Issuer::Microsoft);
        credential.authenticate_key(nonce, device_key)?;
        assert!(
            credential
                .authenticate_key(other.first_chunk().unwrap(), device_key)
                .is_err()
        );
        assert!(
            credential
                .authenticate_key(nonce, other.last_chunk::<128>().unwrap())
                .is_err()
        );
    }
    Ok(())
}

fn message(packets: &[&[u8]], radio_header: usize, command: u8, sequence: u8) -> Vec<u8> {
    let mut receiver = Receiver::default();
    let now = Instant::now();
    for packet in packets {
        let Some((frame, _)) = packet.get(radio_header..).and_then(Frame::decode) else {
            continue;
        };
        if frame.command == command
            && frame.sequence == sequence
            && frame.valid_flags()
            && let Some(message) = receiver.receive(frame, now).message
        {
            return message.into_owned();
        }
    }
    panic!("missing captured command {command} with sequence {sequence}")
}

#[test]
#[ignore = "requires the Elite Series 2 Windows capture in XAX_TEST_GIP_V2_CAPTURE"]
fn production_v2_attestation_capture() -> io::Result<()> {
    let raw = slim_capture()?;
    let packets = usb_packets(&raw);
    assert_eq!(
        fingerprint(&message(&packets[3002..=3016], 64, 4, 2)),
        "8b342e0d1703902fcbb9f6b401656859fe817d519c9351de258446bc32c3f3e6"
    );
    // Check the radio parser against actual USB transfers before replaying the
    // reassembled handshake. Record 3298 is protected traffic on the same link.
    let ap = [0x62, 0x45, 0xbd, 0x01, 0xe7, 0x81];
    let controller = [0x7e, 0xed, 0x82, 0x45, 0xcc, 0x9c];
    assert_eq!(
        wire::decode(packets[3282], ap),
        Some(Event::Encrypt(1, controller))
    );
    assert_eq!(
        &packets[3266][60..66],
        &[6, crate::gip::SYSTEM, 10, 2, 1, 0]
    );
    for (index, encrypted, command) in [(3038, false, 6), (3298, true, 0x1e)] {
        let Some(crate::wire::Event::Gip(slot, sender, secured, data, _, _)) =
            crate::wire::decode(packets[index], ap)
        else {
            panic!("missing GIP frame in Windows USB record {index}")
        };
        assert_eq!((slot, sender, secured), (1, controller, encrypted));
        assert_eq!(Frame::decode(data).unwrap().0.command, command);
    }
    replay_handshake(&packets[3034..=3262], ELITE_ATTESTATION)
}

#[test]
#[ignore = "requires the Xbox One S Windows capture in XAX_TEST_GIP_ONE_S_CAPTURE"]
fn one_s_v2_capture() -> io::Result<()> {
    let file = env::var_os("XAX_TEST_GIP_ONE_S_CAPTURE").expect("set XAX_TEST_GIP_ONE_S_CAPTURE");
    let raw = fs::read(file)?;
    assert_eq!(
        sha256(&raw),
        ONE_S,
        "expected the Xbox One S Windows capture (firmware 3.1.1221.0)"
    );
    let packets = usb_packets(&raw);
    // The One S splits Device Finished across two fragments followed by a
    // completion marker. Include the marker so the receiver delivers it.
    replay_handshake(&packets[346..=568], ONE_S_ATTESTATION)?;

    // Use the recorded controller's own metadata to decode its protected
    // input after the recorded radio encryption request.
    let ap = packets[298][40..46].try_into().unwrap();
    let Some(Event::Gip(slot, mac, false, announce, _, _)) = wire::decode(packets[298], ap) else {
        panic!("missing One S announcement");
    };
    let identity = Identity::parse(Frame::decode(announce).unwrap().0.payload).unwrap();
    let [major, minor, ..] = identity.firmware();
    let metadata = message(&packets[318..=336], 64, 4, 1);
    assert_eq!(
        fingerprint(&metadata),
        "216f6ea5bd891c9b1f50ea740143420bad0b39aebb0d3bb00fa86c5fe6288e0c"
    );
    let profile = crate::metadata::profile(
        &metadata,
        (identity.vendor(), identity.product()),
        (major, minor),
    )
    .unwrap();
    assert_eq!(&packets[570][60..66], &[6, crate::gip::SYSTEM, 10, 2, 1, 0]);
    assert_eq!(
        wire::decode(packets[586], ap),
        Some(Event::Encrypt(slot, mac))
    );
    for (record, pressed, stick_x) in [(738, 0, 2526), (2290, 1, 1629), (2304, 0, 1629)] {
        let Some(Event::Gip(id, peer, true, data, _, _)) = wire::decode(packets[record], ap) else {
            panic!("missing protected input at One S record {record}");
        };
        assert_eq!((id, peer), (slot, mac));
        let frame = Frame::decode(data).unwrap().0;
        let events = crate::gamepad::report(profile, frame.command, frame.payload).unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.event_type() == evdev::EventType::KEY
                    && e.code() == evdev::KeyCode::BTN_SOUTH.0
                    && e.value() == pressed)
        );
        assert!(
            events
                .iter()
                .any(|e| e.event_type() == evdev::EventType::ABSOLUTE
                    && e.code() == evdev::AbsoluteAxisCode::ABS_X.0
                    && e.value() == stick_x)
        );
    }
    Ok(())
}

fn replay_handshake(packets: &[&[u8]], excerpt: &str) -> io::Result<()> {
    // Each bounded recording has one exchange, with a separate message
    // per sequence number in each direction (including all its fragments).
    let host = |seq| message(packets, 60, 6, seq);
    let device = |seq| message(packets, 64, 6, seq);
    let (mut auth, _) = Exchange::begin()?;
    let Reply::Data(request) = auth.receive(&device(1))? else {
        panic!()
    };
    assert_eq!(request, host(2));
    let Reply::Data(fresh) = auth.receive(&device(2))? else {
        panic!()
    };
    let recorded_hello = host(3);
    let fields = [
        &recorded_hello[10..42],
        &device(4)[10..],
        &device(5)[10..266],
        &device(6)[10..],
    ]
    .concat();
    assert_eq!(fingerprint(&fields), excerpt);
    assert_eq!(&fresh[..10], &recorded_hello[..10]);
    assert_eq!(&fresh[42..], &recorded_hello[42..]);
    // A signature from the recording can only be replayed with its original challenge.
    auth.random[..32].copy_from_slice(&recorded_hello[10..42]);
    auth.transcript = Sha256::new();
    assert_eq!(auth.hello_message(), recorded_hello);
    let Reply::Data(request) = auth.receive(&device(3))? else {
        panic!()
    };
    assert_eq!(request, host(4));
    let Reply::Data(request) = auth.receive(&device(4))? else {
        panic!()
    };
    assert_eq!(request, host(5));
    let Reply::VerifiedCertificate(request) = auth.receive(&device(5))? else {
        panic!()
    };
    assert_eq!(request, host(6));
    let Reply::VerifiedDeviceKey(host_key) = auth.receive(&device(6))? else {
        panic!()
    };
    let recorded_key = host(7);
    assert_eq!(&host_key[..10], &recorded_key[..10]);
    assert_eq!(&host_key[74..], &recorded_key[74..]);
    let Reply::Data(finish) = auth.receive(&device(7))? else {
        panic!()
    };
    assert_eq!(&finish[..10], &host(8)[..10]);
    let Reply::Data(request) = auth.receive(&device(8))? else {
        panic!()
    };
    assert_eq!(request, host(9));
    // This run has its own ECDH private key, so the captured Finished must fail.
    let mut recorded_finish = device(9);
    assert_eq!(&recorded_finish[6..10], &[0x27, 2, 0, 64]);
    assert_eq!(
        auth.receive(&recorded_finish).err().unwrap().to_string(),
        "device Finished proof did not verify"
    );
    // Reconstruct the transcript from wire records and the two fresh host
    // responses. Only the transcript proof is replaced for this test session.
    let mut transcript = Sha256::new();
    transcript.update(&recorded_hello[6..recorded_hello.len() - 8]);
    for sequence in 4..=6 {
        transcript.update(&device(sequence)[6..]);
    }
    transcript.update(&host_key[6..host_key.len() - 8]);
    let host_proof = prf::<32>(
        &*auth.secret,
        b"Host Finished",
        &transcript.clone().finish(),
    )?;
    assert_eq!(&finish[10..42], &*host_proof);
    transcript.update(&finish[6..finish.len() - 8]);
    let device_proof = prf::<32>(&*auth.secret, b"Device Finished", &transcript.finish())?;
    recorded_finish[10..42].copy_from_slice(&*device_proof);
    let nonces = [&recorded_hello[10..42], &device(4)[10..42]].concat();
    let expected = prf::<16>(
        &*auth.secret,
        b"EXPORTER DAWN data channel session key for controller",
        &nonces,
    )?;
    let Reply::Key(key) = auth.receive(&recorded_finish)? else {
        panic!("missing session key after verified v2 Finished");
    };
    assert_eq!(*key, *expected);
    Ok(())
}
