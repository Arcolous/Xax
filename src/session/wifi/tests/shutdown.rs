// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
#[ignore = "requires Linux abstract Unix sockets"]
fn linux_status_wifi_pair_wait_and_unpair_use_the_same_writable_profile() -> io::Result<()> {
    use std::{io::Write, net::Shutdown, os::unix::net::UnixStream};

    let port = format!("wifi:test{}", std::process::id());
    let address = control_socket::adapter(&port)?;
    let mut control = control_socket::Server::new(address.clone())?;
    let mut request = |s: &mut Session<Wifi<Recording>>, command: &str| -> io::Result<UnixStream> {
        let mut reader = UnixStream::connect_addr(&address)?;
        reader.set_read_timeout(Some(Duration::from_secs(1)))?;
        reader.write_all(command.as_bytes())?;
        reader.shutdown(Shutdown::Write)?;
        s.service(Some(&mut control), None, Instant::now())?;
        Ok(reader)
    };
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-wifi-control-{}", crate::hex(&salt)));
    let mac = saved::automatic(&dir, AP)?;
    let mut radio = Wifi::new(mac, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::load(&dir, mac)?);
    let waiting = request(&mut s, "pair --wait")?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    assert!(s.bonds.authorize(FIRST, bond, Instant::now())?);
    connect(&mut s, 1, FIRST, 1)?;
    assert!(io::read_to_string(waiting)?.starts_with("OK Paired "));
    assert!(io::read_to_string(request(&mut s, "paired")?)?.contains("7e0203040506"));
    assert_eq!(
        io::read_to_string(request(&mut s, "unpair 1")?)?,
        "OK Unpaired 7e0203040506"
    );
    assert!(Bonds::load(&dir, mac)?.paired().is_empty());
    std::fs::remove_dir_all(dir)
}

#[test]
fn unpair_powers_off_only_the_selected_gamepad_on_its_next_wake() -> io::Result<()> {
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-unpair-{}", crate::hex(&salt)));
    let now = Instant::now();
    let mut bonds = Bonds::load(&dir, AP)?;
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    for mac in [FIRST, SECOND] {
        bonds.invite(mac, now);
        assert!(bonds.authorize(mac, bond, now)?);
    }
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, now, bonds);
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    let mut reply = Vec::new();
    s.adapter_command("unpair 7e0203040506", Instant::now(), &mut reply)?;
    assert_eq!(reply, b"OK Unpaired 7e0203040506");
    assert!(!s.r.peers.contains_key(&1) && !s.clients.0.contains_key(&1));
    assert_eq!(
        Bonds::load(&dir, AP)?
            .paired()
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [SECOND]
    );
    assert!(s.r.io.frames.borrow().is_empty());
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    s.wifi_packet(&mut encrypted(SECOND, 2, 3, &input), Instant::now())?;
    assert!(s.clients.0[&2].input_ready());
    assert!(s.r.io.frames.borrow().iter().all(|f| f[4..10] == SECOND));
    s.r.io.frames.borrow_mut().clear();
    s.wifi_packet(&mut packet(FIRST, 0x1188, &input), Instant::now())?;
    s.r.io.error.set(Some(nix::libc::EAGAIN));
    poll(&mut s, FIRST)?;
    assert!(s.r.io.frames.borrow().is_empty());
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    assert!(s.r.stations.power_offs.is_empty());
    let mut sent = s.r.io.frames.borrow_mut();
    assert_eq!(sent.len(), 1);
    let (header, body) = sent[0].split_first_chunk_mut::<26>().unwrap();
    assert_eq!(&header[4..10], FIRST);
    let (_, payload) = ccmp::Key::new(&[1; 16], 1)?.open(header, body).unwrap();
    assert!(matches!(payload, [5, SYSTEM, _, 1, 4, 5, SYSTEM, _, 1, 1]));
    std::fs::remove_dir_all(dir)
}

#[test]
fn unpaired_power_off_refusal_spares_other_players() -> io::Result<()> {
    use nix::libc::{EINVAL, ENODEV, EOPNOTSUPP};

    for policy in [RadioPolicy::REFERENCE, intel_card().card_policy(FULL_TX)] {
        let owns_station = policy.delivery == ControllerDelivery::DriverUapsd;
        for errno in [ENODEV, EINVAL, EOPNOTSUPP] {
            let mut radio = Wifi::new(
                AP,
                vec![36],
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
            connect(&mut s, 1, FIRST, 1)?;
            connect(&mut s, 2, SECOND, 2)?;
            s.expire_wifi(Instant::now())?;

            // Model the state immediately after forgetting the first controller.
            s.bonds = Bonds::fixture([SECOND]);
            s.disconnect_unpaired(FIRST, "unpaired")?;
            assert!(s.r.stations.power_offs.contains_key(&FIRST));
            assert_eq!(s.r.stations.owned.contains_key(&FIRST), owns_station);
            s.r.io.error.set(Some(errno));
            let result = poll(&mut s, FIRST);
            assert!(s.r.io.error.get().is_none());
            if errno == ENODEV {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(ENODEV));
                continue;
            }
            result?;
            s.expire_wifi(Instant::now())?;
            assert!(!s.r.stations.power_offs.contains_key(&FIRST));
            assert!(!s.r.stations.owned.contains_key(&FIRST));
            assert_eq!(s.r.stations.owned.contains_key(&SECOND), owns_station);
            let input = gip::packet(0x20, 0, 2, &[1; 14]);
            s.wifi_packet(&mut encrypted(SECOND, 2, 3, &input), Instant::now())?;
            assert_eq!(s.clients.0[&2].wireless(Instant::now()).input_reports, 2);
        }
    }
    Ok(())
}

#[test]
fn unpair_never_powers_off_a_wheel_or_a_later_session() -> io::Result<()> {
    for case in ["wheel", "timeout", "new pairing"] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        if case == "wheel" {
            let client = s.clients.0.get_mut(&1).unwrap();
            let ep = client.endpoints.get_mut(&0).unwrap();
            ep.pad.as_mut().unwrap().profile.layout = metadata::Layout::Wheel;
        }
        s.r.io.frames.borrow_mut().clear();
        s.bonds = Bonds::fixture([]);
        s.disconnect_unpaired(FIRST, "unpaired")?;
        if case == "timeout" {
            s.expire_wifi(Instant::now() + Duration::from_secs(1))?;
        } else if case == "new pairing" {
            s.start_pairing(Instant::now())?;
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), Instant::now())?;
            assert_eq!(s.pair.candidate, Some(FIRST));
        }
        assert!(s.r.stations.power_offs.is_empty());
        poll(&mut s, FIRST)?;
        assert!(s.r.io.frames.borrow().iter().all(|f| f[0] != 0x88));
    }
    Ok(())
}

#[test]
fn suspend_closes_pairing_and_cancels_only_unfinished_invitations() -> io::Result<()> {
    for invited in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        s.start_pairing(Instant::now())?;
        if invited {
            s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            assert!(s.bonds.invited(SECOND, Instant::now()));
        }
        s.prepare_sleep()?;
        assert_eq!(*s.r.io.beacons.borrow(), [true, false]);
        assert!(s.pair.opened_at.is_none() && s.pair.candidate.is_none());
        assert!(matches!(
            s.pair.feedback,
            Some(status::PairingFeedback::Cancelled)
        ));
        assert!(!s.bonds.admits(SECOND, Instant::now()));
        assert!(s.bonds.admits(FIRST, Instant::now()));
        assert_eq!(s.r.peers.len(), 1);
        assert_eq!(s.r.peers[&1].mac, FIRST);
    }
    Ok(())
}

#[test]
fn suspend_replaces_stale_work_and_uses_only_each_protected_peers_wakes() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let third = [0x72; 6];
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND, third]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.r.io.frames.borrow_mut().clear();
    s.r.gip(1, FIRST, true, &gip::packet(5, SYSTEM, 8, &[1]))?;
    s.prepare_sleep()?;
    let input = gip::packet(0x20, 0, 2, &[1; 14]);
    for mut bad in [
        packet(third, 0, &[0; 14]),
        encrypted(FIRST, 1, 2, &input),
        encrypted(FIRST, 2, 3, &input),
        packet(SECOND, 0x1188, &input),
    ] {
        s.sleep_packet(&mut bad, Instant::now())?;
    }
    assert_eq!(s.clients.0.len(), 2);
    assert!(s.r.io.frames.borrow().is_empty());
    s.sleep_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), Instant::now())?;
    s.sleep_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
    s.sleep_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), Instant::now())?;
    s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), Instant::now())?;
    s.sleep_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), Instant::now())?;
    let mut frames = s.r.io.frames.borrow_mut();
    assert_eq!(frames.len(), 4);
    for (i, frame) in frames.iter_mut().enumerate() {
        let (peer, key) = [(SECOND, 2), (FIRST, 1)][i % 2];
        let (header, body) = frame.split_first_chunk_mut::<26>().unwrap();
        assert_eq!(&header[4..10], peer);
        let (_, payload) = ccmp::Key::new(&[key; 16], 1)?.open(header, body).unwrap();
        if i < 2 {
            assert_eq!(&payload[4..], crate::gamepad::stop_rumble());
        } else {
            assert!(matches!(payload, [5, SYSTEM, _, 1, 4, 5, SYSTEM, _, 1, 1]));
        }
    }
    assert!(s.r.peers.values().all(|p| p.pending.borrow().is_empty()));
    Ok(())
}

#[test]
fn wake_test_requires_shutdown_then_new_encrypted_input_from_the_same_controller() -> io::Result<()>
{
    let now = Instant::now();
    for after in [FIRST, SECOND] {
        let mut test = wake::Trial::new(now);
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
        s.read_only = true;
        assert!(!test.observe(&s, now)?);
        assert!(test.ready(&s).is_err());
        assert!(test.resumed(now).is_err());
        connect(&mut s, 1, FIRST, 1)?;
        assert!(!test.observe(&s, now)?);
        test.ready(&s)?;
        assert!(s.wake_ready().is_err());
        s.prepare_sleep()?;
        assert!(s.wake_ready().is_err());
        s.r.io.error.set(Some(nix::libc::ENOBUFS));
        s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        assert!(s.wake_ready().is_err());
        for _ in 0..3 {
            s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        }
        s.wake_ready()?;
        test.ready(&s)?;
        drop(s);
        drop(radio);
        test.resumed(now)?;
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
        s.read_only = true;
        assert!(!test.observe(&s, now)?);
        identify(&mut s, 1, after, 2)?;
        let now = Instant::now();
        let input = gip::packet(0x20, 0, 1, &[0; 14]);
        // A stale report sealed under the old session key is no evidence.
        s.wifi_packet(&mut encrypted(after, 1, 2, &input), now)?;
        assert!(!test.observe(&s, now)?);
        s.wifi_packet(&mut encrypted(after, 2, 2, &input), now)?;
        if after == FIRST {
            assert!(test.observe(&s, now)?);
        } else {
            assert!(test.observe(&s, now).is_err());
        }
    }
    Ok(())
}

#[test]
fn wake_test_times_out_or_rejects_ambiguous_input() -> io::Result<()> {
    let now = Instant::now();
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
    let mut test = wake::Trial::new(now);
    let late = now + Duration::from_secs(90);
    assert_eq!(
        test.observe(&s, late).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    connect(&mut s, 1, FIRST, 1)?;
    assert!(!test.observe(&s, now)?);
    assert!(test.observe(&s, late).is_err());
    connect(&mut s, 2, SECOND, 2)?;
    assert!(test.ready(&s).is_err());
    assert!(test.observe(&s, now).is_err());
    test.resumed(now)?;
    assert_eq!(
        test.observe(&s, now + Duration::from_secs(45))
            .unwrap_err()
            .kind(),
        io::ErrorKind::TimedOut
    );
    Ok(())
}
