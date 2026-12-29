// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;
use crate::{bonds::Bonds, gip, metadata, radio::synthetic_slim::with_original_radio};
use std::os::unix::net::UnixDatagram;

fn round_trip(radio: Mac, pads: &[Held], store: &mut Store) -> io::Result<Vec<Held>> {
    let (a, b) = socket::socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
    )?;
    send(&a, radio, pads)?;
    store.handle(b)?;
    let (returned, pads) = receive(&a)?;
    assert_eq!(returned, radio);
    Ok(pads)
}

pub(in crate::session) fn switch(
    radio: Mac,
    from: &mut Session<impl Wireless>,
    to: &mut Session<impl Wireless>,
) -> io::Result<()> {
    let mut store = Store::default();
    let parked = from.release_pads(GRACE)?;
    assert!(!parked.is_empty());
    assert!(round_trip(radio, &parked, &mut store)?.is_empty());
    drop(parked);
    store.service(clock()?);
    assert!(round_trip([2; 6], &[], &mut store)?.is_empty());
    to.accept_pads(round_trip(radio, &[], &mut store)?)?;
    assert!(round_trip(radio, &[], &mut store)?.is_empty());
    Ok(())
}

fn held(peer: Mac, expires: i64) -> io::Result<(Held, UnixDatagram)> {
    let (fd, reader) = UnixDatagram::pair()?;
    fd.set_nonblocking(true)?;
    let profile = metadata::profile(&metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
    let hello = super::super::tests::hello(0, 0x045e, 0x02d1, [1, 0, 0, 0]);
    Ok((
        Held {
            player: Player {
                mac: peer,
                slot: 1,
                bond: Bonds::fixture([peer]).credential(peer).unwrap(),
                identity: gip::Identity::parse(&hello[4..]).unwrap(),
                nickname: None,
                expires,
            },
            pad: Pad::with_test_fd(profile, fd.into()),
        },
        reader,
    ))
}

#[test]
fn usb_departure_during_sleep_preparation_keeps_the_gamepad() -> io::Result<()> {
    use crate::session::{Endpoint, Event, Link, Packet};
    with_original_radio(|radio, _| {
        let mac = [2; 6];
        let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([mac]));
        s.handle(Some(Event::Associate(mac)), Instant::now())?;
        let client = s.clients.0.get_mut(&1).unwrap();
        let (device, reader) = held(mac, 0)?;
        reader.set_nonblocking(true)?;
        client.link = Link::Encrypted;
        client.endpoints.insert(
            0,
            Endpoint {
                identity: Some(device.player.identity),
                protected: true,
                input_seen: true,
                pad: Some(device.pad),
                ..Endpoint::default()
            },
        );
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Ok(Packet {
            received: Instant::now(),
            data: vec![0, 0, 0xe0, 8, 1, 0, 0, 0, 0],
        }))
        .unwrap();
        s.power_off_clients(&rx)?;
        assert!(s.clients.0.is_empty());
        assert!(reader.recv(&mut [0; 2048])? > 0);
        let pads = s.release_pads(GRACE)?;
        assert_eq!(pads.len(), 1);
        assert_eq!(pads[0].player.mac, mac);
        Ok(())
    })
}

#[test]
fn wifi_handoff_holds_neutral_devices_for_one_minute_without_renewal() -> io::Result<()> {
    use crate::session::{Endpoint, Event, Link};
    with_original_radio(|radio, _| {
        let mac = [2; 6];
        let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([mac]));
        for (grace, seconds) in [(GRACE, 30), (WIFI_HANDOFF, 60)] {
            s.handle(Some(Event::Associate(mac)), Instant::now())?;
            let client = s.clients.0.get_mut(&1).unwrap();
            let (device, reader) = held(mac, 0)?;
            reader.set_nonblocking(true)?;
            client.link = Link::Encrypted;
            client.endpoints.insert(
                0,
                Endpoint {
                    identity: Some(device.player.identity),
                    protected: true,
                    input_seen: true,
                    pad: Some(device.pad),
                    ..Endpoint::default()
                },
            );
            let start = clock()?;
            let pads = s.release_pads(grace)?;
            let end = clock()?;
            assert_eq!(pads.len(), 1);
            assert!(reader.recv(&mut [0; 2048])? > 0);
            let deadline = pads[0].player.expires;
            let ns = seconds * 1_000_000_000;
            assert!((start + ns..=end + ns).contains(&deadline));
            assert!(
                pads[0]
                    .player
                    .remaining(deadline - 60_000_000_001)
                    .is_none()
            );
            let mut store = Store::default();
            let profile = [0x62; 6];
            round_trip(profile, &pads, &mut store)?;
            drop(pads);
            store.service(start + 35_000_000_000);
            let returned = round_trip(profile, &[], &mut store)?;
            assert_eq!(returned.len(), usize::from(grace == WIFI_HANDOFF));
            if grace == WIFI_HANDOFF {
                s.accept_pads(returned)?;
                let paused = s.reconnects.0.pop_front().unwrap().pad.unwrap();
                let ep = s
                    .clients
                    .0
                    .get_mut(&1)
                    .unwrap()
                    .endpoints
                    .get_mut(&0)
                    .unwrap();
                ep.returning = Some(paused);
                let again = s.release_pads(WIFI_HANDOFF)?;
                assert!(again[0].player.expires <= deadline);
            }
            s.remove(1, "handoff test")?;
        }
        Ok(())
    })
}

#[test]
fn device_survives_a_separate_holder_process() -> io::Result<()> {
    use std::process::{Command, Stdio};
    const CHILD: &str = "XAX_TEST_GAMEPAD_HOLDER";
    if std::env::var_os(CHILD).is_some() {
        let mut store = Store::default();
        let peer = io::stdin().as_fd().try_clone_to_owned()?;
        store.handle(peer.try_clone()?)?;
        store.service(clock()?);
        return store.handle(peer);
    }
    let (client, server) = socket::socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
    )?;
    let radio = [0x62; 6];
    let (device, reader) = held([4; 6], clock()? + GRACE.as_nanos() as i64)?;
    reader.set_nonblocking(true)?;
    // Drop the sender's last copy before exec. Collect the reply only
    // after the holder exits, when only the queued descriptor is left.
    send(&client, radio, &[device])?;
    send(&client, radio, &[])?;
    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "session::gamepads::tests::device_survives_a_separate_holder_process",
        ])
        .env(CHILD, "1")
        .stdin(server)
        .stdout(Stdio::null())
        .status()?;
    assert!(status.success());
    assert!(receive(&client)?.1.is_empty());
    let (owner, mut devices) = receive(&client)?;
    assert_eq!(owner, radio);
    assert_eq!(devices.len(), 1);
    devices[0]
        .pad
        .auxiliary(crate::gamepad::AuxiliaryInput::Guide(true))?;
    assert!(reader.recv(&mut [0; 128])? > 0);
    Ok(())
}

#[test]
#[ignore = "requires local Unix socket binding and peer credentials"]
fn linux_status_gamepad_holder_checks_both_peers() -> io::Result<()> {
    let addr =
        UnixAddr::new_abstract(format!("xax.holder.test.{}", std::process::id()).as_bytes())?;
    let listener = listen(addr)?;
    let client = socket()?;
    socket::connect(client.as_raw_fd(), &addr)?;
    let server = socket::accept4(&listener, SockFlag::SOCK_CLOEXEC)?;
    check_peer(&client)?;
    check_peer(&server)?;
    send(&client, [0x62; 6], &[])?;
    Store::default().handle(server)?;
    assert!(receive(&client)?.1.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires writable /dev/uinput and access to the resulting event device"]
fn linux_gamepad_reader_survives_handoff() -> io::Result<()> {
    let radio = [0x62; 6];
    let (mut device, _) = held([4; 6], clock()? + GRACE.as_nanos() as i64)?;
    device.pad = Pad::create(
        device.player.slot,
        "Xbox One Wireless Controller",
        None,
        (0x045e, 0x02d1),
        0x100,
        device.pad.profile,
        None,
    )?;
    let reader = crate::gamepad::tests::reader(&mut device.pad)?;
    let pressed = || {
        reader
            .get_key_state()
            .map(|keys| keys.contains(evdev::KeyCode::BTN_SOUTH))
    };
    let mut report = [0; 14];
    report[0] = 0x10;
    device.pad.input(0x20, &report)?;
    assert!(pressed()?);
    device.pad.neutralize()?;
    let mut store = Store::default();
    round_trip(radio, &[device], &mut store)?;
    assert!(!pressed()?);
    let mut returned = round_trip(radio, &[], &mut store)?;
    returned[0].pad.input(0x20, &report)?;
    assert!(pressed()?);
    Ok(())
}

#[test]
fn handoff_drops_stale_bonds_renames_and_expired_devices() -> io::Result<()> {
    with_original_radio(|radio, _| {
        let mac = [4; 6];
        let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([mac]));
        let now = clock()?;
        let deadline = now + 15_000_000_000;
        let (mut changed, _a) = held(mac, deadline)?;
        changed.player.bond.fingerprint[0] ^= 1;
        let (mut renamed, _b) = held(mac, deadline)?;
        renamed.player.nickname = Some("Old".into());
        let (expired, _c) = held(mac, now)?;
        let (forgotten, _d) = held([6; 6], deadline)?;
        for pad in [changed, renamed, expired, forgotten] {
            s.accept_pads(vec![pad])?;
            assert!(s.reconnects.0.is_empty());
        }
        let (valid, _e) = held(mac, deadline)?;
        s.accept_pads(vec![valid])?;
        let original = s.reconnects.0[0].pad.as_ref().unwrap().until;
        assert!(original <= Instant::now() + Duration::from_secs(15));
        let parked = s.release_pads(WIFI_HANDOFF)?;
        assert_eq!(parked.len(), 1);
        assert!(parked[0].player.expires <= deadline);
        Ok(())
    })
}

#[test]
fn holder_wakes_for_feedback_a_new_driver_and_expiry() -> io::Result<()> {
    let (listener, driver) = UnixDatagram::pair()?;
    let listener: OwnedFd = listener.into();
    let mut store = Store::default();
    let radio = [0x62; 6];
    let (device, reader) = held([2; 6], clock()? + 1_000_000_000)?;
    store.0.insert(radio, vec![device]);
    nix::unistd::write(&reader, &[0; size_of::<evdev::InputEvent>()])?;
    assert!(!store.wait(&listener)?);
    store.service(clock()?);
    assert_eq!(store.0[&radio].len(), 1);
    store.0.get_mut(&radio).unwrap()[0].player.expires = clock()? + 5_000_000;
    assert!(!store.wait(&listener)?);
    store.service(clock()?);
    assert!(store.0.is_empty());
    nix::unistd::write(&driver, &[1])?;
    assert!(store.wait(&listener)?);
    Ok(())
}

#[test]
fn holder_expires_each_controller_and_rejects_missing_descriptors() -> io::Result<()> {
    let mut store = Store::default();
    let radio = [0x62; 6];
    let (one, _a) = held([2; 6], 401)?;
    let (mut two, _b) = held([4; 6], 405)?;
    two.player.slot = 2;
    assert!(round_trip(radio, &[one, two], &mut store)?.is_empty());
    store.service(400);
    assert_eq!(store.0[&radio].len(), 2);
    store.service(401);
    assert_eq!(store.0[&radio].len(), 1);
    assert_eq!(store.0[&radio][0].player.slot, 2);
    store.service(405);
    assert!(store.0.is_empty());

    let (a, b) = socket::socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )?;
    let (pad, _c) = held([2; 6], 100)?;
    let record = (&pad.player, pad.pad.parked());
    let data = serde_json::to_vec(&(radio, [record]))?;
    nix::unistd::write(&a, &data)?;
    assert_eq!(
        store.handle(b).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(store.0.is_empty());
    Ok(())
}
