use super::*;
use adaptive::{Adaptive, Profile, Reply, Tx};
use nix::libc::{EAGAIN, EBUSY, EEXIST, EINVAL, ENOBUFS, EOPNOTSUPP, EPERM, ETIMEDOUT};

fn card(caps: TxCapabilities, preferred: Option<Profile>) -> Wifi<Recording> {
    let io = Recording {
        policy: hardware::Device::default().card_policy(caps),
        ..Recording::default()
    };
    let mode = Mode::Dedicated(None);
    let mut radio = Wifi::new(AP, vec![36, 40, 1], io);
    radio.pairing_support = pairing::Support::select(mode, caps);
    radio.adaptive = Some(Adaptive::new(
        mode,
        caps,
        false,
        true,
        preferred.map(|p| (FIRST, p)),
    ));
    radio
}

fn preference(tx: Tx, reply: Reply) -> Profile {
    Profile {
        play: Default::default(),
        go: false,
        down: true,
        channel: 36,
        tx,
        reply,
    }
}

fn panda() -> hardware::Device {
    hardware::Device {
        driver: Some("mt76x0u".into()),
        bus: Some(hardware::Bus::Usb),
        vendor: Some("0e8d".into()),
        product: Some("7610".into()),
    }
}

#[test]
fn successful_first_identify_keeps_measured_card_and_receiver_rates() -> io::Result<()> {
    let receiver = Mode::Receiver {
        ifindex: 42,
        resume: None,
    };
    let mt7922 = hardware::tests::mt7922_card().card_policy(FULL_TX);
    let intel = intel_43f0().card_policy(FULL_TX);
    let panda = panda().card_policy(FULL_TX);
    for (mode, channel, policy, driver_rate) in [
        (receiver, 11, RadioPolicy::REFERENCE, false),
        (Mode::Share, 44, mt7922, false),
        (Mode::Dedicated(None), 36, mt7922, false),
        (Mode::Share, 161, intel, true),
        (Mode::Dedicated(None), 36, panda, false),
        (Mode::Dedicated(None), 1, panda, false),
    ] {
        let io = Recording {
            policy,
            ..Recording::default()
        };
        let mut r = Wifi::new(AP, vec![channel], io);
        r.pairing_support = pairing::Support::select(mode, FULL_TX);
        if policy.adapt.for_mode(mode).delivery {
            r.adaptive = Some(Adaptive::new(mode, FULL_TX, false, true, None));
        }
        let now = Instant::now();
        let mut s = Session::new(&mut r, false, now, Bonds::fixture([FIRST]));
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
        s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), now)?;
        poll(&mut s, FIRST)?;
        let identify = s.r.io.frames.borrow().last().unwrap().clone();
        assert_eq!(&identify[24..], [6, 0, 4, SYSTEM, 1, 0]);
        let seq = u16::from_le_bytes([identify[22], identify[23]]);
        s.r.peers.get_mut(&1).unwrap().acknowledge_identify(seq, 1);
        poll(&mut s, FIRST)?;
        assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
        assert_eq!(s.r.peers[&1].delivery, ControllerDelivery::HostManaged);
        assert!(
            s.r.io.rates.borrow()[1..]
                .iter()
                .all(|&driver| driver == driver_rate)
        );
        assert!(s.r.io.stations.borrow().is_empty());
        assert!(s.r.io.changes.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn measured_defaults_and_receiver_roles_are_pinned() {
    let receiver = Mode::Receiver {
        ifindex: 42,
        resume: None,
    };
    assert_eq!(
        RadioPolicy::CARD.adapt.for_mode(receiver),
        adaptive::Permissions::PINNED
    );
    for mode in [Mode::Dedicated(None), Mode::Share, Mode::Independent] {
        for policy in [
            RadioPolicy::REFERENCE,
            hardware::tests::mt7922_card().card_policy(FULL_TX),
            intel_43f0().card_policy(FULL_TX),
        ] {
            assert_eq!(policy.adapt.for_mode(mode), adaptive::Permissions::PINNED);
        }
        for policy in [
            panda().card_policy(FULL_TX),
            intel_card().card_policy(FULL_TX),
            RadioPolicy::CARD,
        ] {
            let permissions = policy.adapt.for_mode(mode);
            assert!(permissions.role && permissions.delivery && permissions.learn);
            assert_eq!(permissions.station, matches!(mode, Mode::Dedicated(_)));
            assert_eq!(permissions.channel, mode == Mode::Dedicated(None));
        }
    }
}

#[test]
fn explicit_pairing_refusal_can_use_one_monitor_reply_without_a_cookie() -> io::Result<()> {
    for errno in [EOPNOTSUPP, EINVAL, EBUSY, EAGAIN, ENOBUFS, ETIMEDOUT] {
        let now = Instant::now();
        let mut radio = card(FULL_TX, None);
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        s.r.io.error.set(Some(errno));
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        let accepted = matches!(errno, EOPNOTSUPP | EINVAL);
        assert_eq!(s.r.io.monitor_retries.get(), u8::from(accepted));
        assert_eq!(s.r.delivery.sent, u8::from(accepted));
        assert_eq!(s.r.io.cookie.get(), 0);
        assert_eq!(s.bonds.invited(FIRST, now), accepted);
        s.expire_wifi(now + Duration::from_secs(8))?;
        assert_eq!(s.r.delivery.missed, 0);
        assert_eq!(s.r.io.frames.borrow().len(), usize::from(accepted));
        assert!(s.r.io.stations.borrow().is_empty());
    }
    for (errno, caps) in [(EPERM, FULL_TX), (EOPNOTSUPP, TxCapabilities::default())] {
        let mut radio = card(caps, None);
        radio.io.error.set(Some(errno));
        assert_eq!(radio.pair(FIRST).unwrap_err().raw_os_error(), Some(errno));
        assert_eq!(radio.io.monitor_retries.get(), 0);
    }
    Ok(())
}

#[test]
fn remembered_pairing_route_stays_on_the_confirmed_band_and_channel() -> io::Result<()> {
    for route in [Reply::Monitor, Reply::Prepared, Reply::Ap] {
        for channel in [36, 40, 1] {
            let mut radio = card(FULL_TX, Some(preference(Tx::Fixed, route)));
            radio.tune(channel, false)?;
            let now = Instant::now();
            let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
            s.start_pairing(now)?;
            // Pairing restarts on the preferred channel. Model the next scan stop.
            s.r.tune(channel, true)?;
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
            assert_eq!(
                s.r.io.monitor_retries.get(),
                u8::from(channel == 36 && route == Reply::Monitor)
            );
            assert_eq!(
                s.r.stations.hint.is_some(),
                channel == 36 && route == Reply::Prepared
            );
            assert_eq!(s.r.delivery.sent, 1);
        }
    }
    Ok(())
}

#[test]
fn identify_retry_changes_only_this_peer_after_a_matching_ack() -> io::Result<()> {
    for err in [None, Some(ENOBUFS), Some(EOPNOTSUPP)] {
        let mut radio = card(FULL_TX, None);
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        for mac in [FIRST, SECOND] {
            s.wifi_packet(&mut packet(mac, 0, &[0; 14]), Instant::now())?;
        }
        s.r.io.frames.borrow_mut().clear();
        s.r.io.rates.borrow_mut().clear();
        let cmd = gip::packet(4, SYSTEM, 1, &[]);
        s.r.gip(1, FIRST, false, &cmd)?;
        poll(&mut s, FIRST)?;
        s.r.io.error.set(err);
        poll(&mut s, FIRST)?;
        if err == Some(ENOBUFS) {
            assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
            assert_eq!(s.r.peers[&1].sequence.get(), 16);
            poll(&mut s, FIRST)?;
        }
        let station = s.r.peers.get_mut(&1).unwrap();
        station.acknowledge_identify(0, 2);
        station.acknowledge_identify(16, 2);
        assert_eq!(station.tx, Some(Tx::Fixed));
        station.acknowledge_identify(16, 1);
        let expected = if err == Some(EOPNOTSUPP) {
            Tx::Fixed
        } else {
            Tx::DriverRate
        };
        assert_eq!(station.tx, Some(expected));
        assert_eq!(s.r.peers[&2].tx, Some(Tx::Fixed));
        assert_eq!(s.r.io.rates.borrow()[..2], [false, true]);
        let sent = s.r.io.frames.borrow();
        assert_eq!(sent.len(), 2);
        assert_eq!(&sent[0][26..], cmd);
        assert_eq!(&sent[1][26..], cmd);
        assert_eq!(&sent[1][22..24], [16, 0]);
    }
    Ok(())
}

#[test]
fn a_delayed_first_ack_keeps_the_panda_rate_even_when_both_copies_arrive() -> io::Result<()> {
    let mut r = card(FULL_TX, None);
    r.io.policy = panda().card_policy(FULL_TX);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    s.r.peers[&1].sequence.set(0xfff0);
    s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 7, &[]))?;
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    let station = s.r.peers.get_mut(&1).unwrap();
    station.acknowledge_identify(0xfff0, 7);
    station.acknowledge_identify(0, 7);
    assert_eq!(station.tx, Some(Tx::Fixed));
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.rates.borrow().last(), Some(&false));
    Ok(())
}

fn expire_identify(s: &mut Session<Wifi<Recording>>, slot: u8, mac: Mac) -> io::Result<()> {
    let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
    s.wifi_packet(&mut packet(mac, 0x1188, &hello), Instant::now())?;
    drain(s, slot)?;
    let ep = s
        .clients
        .0
        .get_mut(&slot)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    ep.request = Some(expired_request());
    s.tick()?;
    assert!(!s.r.peers.contains_key(&slot));
    Ok(())
}

#[test]
fn only_repeated_plain_identify_timeouts_enable_uapsd_on_a_fresh_association() -> io::Result<()> {
    for caps in [
        FULL_TX,
        TxCapabilities {
            new_station: false,
            ..FULL_TX
        },
        TxCapabilities {
            ap_uapsd: false,
            ..FULL_TX
        },
    ] {
        let mut radio = card(caps, None);
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 9)?;
        let other = s.r.peers[&1].tx;
        let last = if caps.ap_uapsd && caps.new_station {
            Tx::Uapsd
        } else {
            Tx::Fixed
        };
        for tx in [Tx::Fixed, Tx::DriverRate, last] {
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            finish_install(&mut s, Instant::now())?;
            assert_eq!(s.r.peers[&2].tx, Some(tx));
            assert_eq!(s.r.peers[&2].delivery, tx.delivery());
            assert_eq!(s.r.stations.owned.contains_key(&SECOND), tx == Tx::Uapsd);
            if tx == Tx::Uapsd {
                assert_eq!(*s.r.io.async_stations.lock().unwrap(), [(SECOND, 1)]);
            }
            expire_identify(&mut s, 2, SECOND)?;
            assert!(s.r.stations.owned.is_empty());
            assert!(s.clients.0[&1].input_ready());
            assert_eq!(s.r.peers[&1].tx, other);
            assert!(s.r.io.changes.borrow().is_empty());
        }
    }
    Ok(())
}

#[test]
fn unsupported_uapsd_falls_back_but_uncertain_or_existing_stations_never_do() -> io::Result<()> {
    for errno in [EOPNOTSUPP, EEXIST, EBUSY, ETIMEDOUT] {
        let mut r = card(FULL_TX, Some(preference(Tx::Uapsd, Reply::Ap)));
        r.io.station_error.set(Some(errno));
        let result = r.associate(1, FIRST);
        if errno == ETIMEDOUT {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        } else {
            assert_eq!(result?, errno == EOPNOTSUPP);
        }
        assert_eq!(r.io.frames.borrow().len(), usize::from(errno == EOPNOTSUPP));
        assert!(r.stations.owned.is_empty());
        if errno == EOPNOTSUPP {
            assert_eq!(r.peers[&1].tx, Some(Tx::DriverRate));
            assert_eq!(r.peers[&1].delivery, ControllerDelivery::HostManaged);
        }
    }
    Ok(())
}

#[test]
fn learned_uapsd_replaces_a_plain_temporary_entry_before_association() -> io::Result<()> {
    let mut r = card(FULL_TX, Some(preference(Tx::Uapsd, Reply::Prepared)));
    r.stations
        .prepare_hint(&r.io, FIRST, Instant::now() + Duration::from_secs(5))?;
    assert!(r.associate(1, FIRST)?);
    assert_eq!(
        *r.io.stations.borrow(),
        [(FIRST, true), (FIRST, false), (FIRST, true)]
    );
    assert_eq!(r.io.deliveries.borrow()[2], ControllerDelivery::DriverUapsd);
    assert_eq!(r.stations.hint, None);
    assert!(r.peers[&1].skip_empty);
    Ok(())
}

#[test]
fn working_observations_require_encrypted_input_once_per_association() -> io::Result<()> {
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    identify(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    assert!(guard.observations.lock().unwrap().is_empty());
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 1, 2, &input), Instant::now())?;
    for _ in 0..5 {
        s.confirm_channel(&guard);
    }
    assert_eq!(guard.observations.lock().unwrap().len(), 1);
    s.remove(1, "test")?;
    connect(&mut s, 1, FIRST, 2)?;
    s.confirm_channel(&guard);
    let observations = guard.observations.lock().unwrap();
    assert_eq!(observations.len(), 2);
    assert_eq!(observations[0].profile, observations[1].profile);
    Ok(())
}

#[test]
fn acknowledgement_cancels_the_alternate_rate_and_protected_failure_cannot_advance_it()
-> io::Result<()> {
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    s.r.gip(1, FIRST, false, &gip::packet(4, SYSTEM, 1, &[]))?;
    poll(&mut s, FIRST)?;
    s.r.peers.get_mut(&1).unwrap().acknowledge_identify(0, 1);
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    s.remove(1, "test")?;
    begin_protected_discovery(&mut s, 1, FIRST, 1)?;
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap()
        .request = Some(expired_request());
    s.tick()?;
    assert!(s.r.peers.is_empty());
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
    Ok(())
}

#[test]
fn exhausted_settings_prioritize_another_band_only_on_the_next_idle_scan() -> io::Result<()> {
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    let deadline = s.pair.until;
    for _ in 0..3 {
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        expire_identify(&mut s, 1, FIRST)?;
    }
    assert!(s.r.io.changes.borrow().is_empty());
    assert_eq!(s.r.channel(), 36);
    assert_eq!(s.pair.until, deadline);
    s.pair.next_scan = Some(Instant::now());
    s.tick()?;
    assert_eq!(s.r.channel(), 1);
    assert_eq!(s.r.scan, [36, 1, 40]);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
    Ok(())
}

#[test]
fn a_rejected_ap_never_consumes_an_attempt_or_exceeds_the_invitation_budget() -> io::Result<()> {
    let now = Instant::now();
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    let sync = || packet(FIRST, 0x70, &[0x70, 1]);
    s.r.io.error.set(Some(EOPNOTSUPP));
    s.wifi_packet(&mut sync(), now)?;
    s.r.io.error.set(Some(EOPNOTSUPP));
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 2, false), now)?;
    assert_eq!(s.r.stations.hint, Some(FIRST));
    s.r.io.error.set(Some(EOPNOTSUPP));
    s.wifi_packet(&mut sync(), now)?;
    s.wifi_packet(&mut sync(), now)?;
    assert_eq!(s.r.delivery.sent, 3);
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    assert_eq!(s.r.io.monitor_retries.get(), 3);
    assert_eq!(s.r.io.cookie.get(), 0);
    assert!(!s.bonds.admits(SECOND, now));
    Ok(())
}

#[test]
fn only_completed_pairing_can_supply_the_reply_route_for_a_saved_controller() -> io::Result<()> {
    for cancel in [true, false] {
        let now = Instant::now();
        let mut r = card(FULL_TX, None);
        let mut s = Session::new(&mut r, false, now, Bonds::fixture([FIRST]));
        s.start_pairing(now)?;
        s.r.io.error.set(Some(EOPNOTSUPP));
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        s.wifi_packet(&mut pairing_status(FIRST, 1, true), now)?;
        assert!(s.r.delivery.acknowledged);
        if cancel {
            s.end_pairing(status::PairingFeedback::Cancelled)?;
        }
        connect(&mut s, 1, FIRST, 1)?;
        let guard = interface::Guard::default();
        s.confirm_channel(&guard);
        let observation = guard.observations.lock().unwrap()[0];
        assert_eq!(observation.reply_confirmed, !cancel);
        assert_eq!(
            observation.profile.reply,
            if cancel { Reply::Ap } else { Reply::Monitor }
        );
        assert_eq!(observation.profile.tx, Tx::Fixed);
    }
    Ok(())
}

#[test]
fn authentication_grace_does_not_renew_an_expired_pairing_window() -> io::Result<()> {
    let now = Instant::now();
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    let end = now + Duration::from_secs(1);
    s.pair.until = end;
    let sync = || packet(FIRST, 0x70, &[0x70, 1]);
    s.wifi_packet(&mut sync(), now)?;
    assert!(s.bonds.invited(FIRST, end));
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), end)?;
    s.wifi_packet(&mut sync(), end)?;
    assert_eq!(s.r.delivery.sent, 1);
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    assert!(s.pair.retry_beacon.is_none());
    assert!(s.r.stations.hint.is_none());
    Ok(())
}

#[test]
fn cached_controller_delivery_cannot_change_another_player_or_trap_a_silent_pad() -> io::Result<()>
{
    let now = Instant::now();
    let mut r = card(FULL_TX, Some(preference(Tx::Uapsd, Reply::Monitor)));
    let mut s = Session::new(&mut r, false, now, Bonds::fixture([FIRST, SECOND]));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    assert_eq!(s.r.peers[&1].tx, Some(Tx::Uapsd));
    assert_eq!(s.r.adaptive.as_ref().unwrap().reply(SECOND, 36), Reply::Ap);
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
    assert_eq!(s.r.peers[&2].tx, Some(Tx::Fixed));
    s.expire_wifi(now + Duration::from_secs(5))?;
    assert!(s.r.stations.owned.is_empty());
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
    Ok(())
}

#[test]
fn refused_uapsd_after_both_host_rates_does_not_stick_or_retune_a_live_link() -> io::Result<()> {
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    for tx in [Tx::Fixed, Tx::DriverRate, Tx::Uapsd] {
        assert_eq!(s.r.adaptive.as_ref().unwrap().select(FIRST, 36), tx);
        if tx == Tx::Uapsd {
            s.r.io.station_error.set(Some(EINVAL));
        }
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        assert_eq!(s.r.peers[&1].delivery, ControllerDelivery::HostManaged);
        expire_identify(&mut s, 1, FIRST)?;
    }
    assert!(s.r.io.changes.borrow().is_empty());
    assert_eq!(s.r.scan, [36, 1, 40]);
    assert_eq!(s.r.adaptive.as_ref().unwrap().select(FIRST, 36), Tx::Fixed);
    Ok(())
}

#[test]
fn returning_to_the_starting_mode_cannot_confirm_a_handoff_as_a_new_start() -> io::Result<()> {
    let mut r = card(FULL_TX, None);
    r.adaptive = Some(Adaptive::new(
        Mode::Independent,
        FULL_TX,
        false,
        false,
        None,
    ));
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    guard.transition(interface::Transition::Shared);
    s.confirm_channel(&guard);
    connect(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    guard.transition(interface::Transition::Independent(vec![36, 1]));
    s.confirm_channel(&guard);
    assert!(!guard.playing.load(Ordering::Relaxed));
    assert!(guard.observations.lock().unwrap().is_empty());
    assert!(s.clients.0[&1].input_ready());
    Ok(())
}

#[test]
fn pairing_route_refusals_never_disconnect_an_existing_player() -> io::Result<()> {
    for caps in [FULL_TX, TxCapabilities::default()] {
        let mut r = card(caps, None);
        let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
        connect(&mut s, 1, FIRST, 1)?;
        let now = Instant::now();
        s.start_pairing(now)?;
        let until = s.pair.until;
        s.r.io.error.set(Some(EOPNOTSUPP));
        s.r.io.monitor_error.set(Some(EINVAL));
        let sync = || packet(SECOND, 0x70, &[0x70, 1]);
        s.wifi_packet(&mut sync(), now)?;
        assert_eq!(s.r.delivery.sent, 0);
        assert!(s.pair.accepts(now));
        assert_eq!(s.pair.until, until);
        assert!(!s.bonds.admits(SECOND, now));
        assert!(s.clients.0[&1].input_ready());
        s.wifi_packet(&mut sync(), now)?;
        assert!(s.bonds.invited(SECOND, now));
        assert!(s.clients.0[&1].input_ready());
        assert!(s.r.io.changes.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn a_rejected_second_rate_cannot_loop_on_the_first_one() -> io::Result<()> {
    let mut r = card(FULL_TX, None);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    for tx in [Tx::Fixed, Tx::DriverRate] {
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
        assert_eq!(s.r.peers[&1].tx, Some(tx));
        if tx == Tx::DriverRate {
            s.r.io.error.set(Some(EOPNOTSUPP));
        }
        expire_identify(&mut s, 1, FIRST)?;
    }
    assert_eq!(s.r.adaptive.as_ref().unwrap().select(FIRST, 36), Tx::Uapsd);
    Ok(())
}

#[test]
fn exhausted_delivery_can_prioritize_the_other_band_across_scan_wrap() -> io::Result<()> {
    for (scan, channel, expected) in [
        (vec![36, 1, 6, 11], 1, 36),
        (vec![36, 1, 40, 44], 40, 1),
        (vec![36, 1, 40, 44], 44, 1),
        (vec![36, 40, 44], 40, 44),
    ] {
        let mut r = card(FULL_TX, None);
        r.scan = scan;
        r.tune(channel, false)?;
        r.io.changes.borrow_mut().clear();
        r.prioritize_other_band();
        assert!(r.io.changes.borrow().is_empty());
        assert_eq!(r.channel(), channel);
        r.next_channel(false)?;
        assert_eq!(r.channel(), expected);
        r.restore_preferred_channel()?;
        assert_eq!(r.channel(), 36);
    }
    Ok(())
}

fn connected_shared_card(go: bool) -> Wifi<Recording> {
    let mut r = card(FULL_TX, None);
    r.scan = vec![36];
    r.shared = true;
    r.adaptive = Some(Adaptive::new(Mode::Share, FULL_TX, go, false, None));
    r.pairing_support = pairing::Support::select(Mode::Share, FULL_TX);
    r
}

#[test]
fn second_controller_refusal_is_local_after_cleanup() -> io::Result<()> {
    use nix::libc::{EIO, ENODEV};
    for (mode, go) in [
        (Mode::Share, false),
        (Mode::Share, true),
        (Mode::Independent, false),
        (Mode::Dedicated(None), false),
    ] {
        for errno in [EOPNOTSUPP, EINVAL, EBUSY, ENODEV, EIO, EPERM] {
            for uapsd in [false, true] {
                let mut r = card(FULL_TX, None);
                r.shared = mode == Mode::Share;
                if r.shared {
                    r.scan.truncate(1);
                }
                r.pairing_support = pairing::Support::select(mode, FULL_TX);
                let preferred = Profile {
                    go,
                    down: false,
                    ..preference(Tx::Uapsd, Reply::Ap)
                };
                r.adaptive = Some(Adaptive::new(
                    mode,
                    FULL_TX,
                    go,
                    false,
                    uapsd.then_some((SECOND, preferred)),
                ));
                let mut s = Session::new(
                    &mut r,
                    false,
                    Instant::now(),
                    Bonds::fixture([FIRST, SECOND]),
                );
                connect(&mut s, 1, FIRST, 1)?;
                s.expire_wifi(Instant::now())?;
                s.r.io.error.set(Some(errno));
                let result = s
                    .wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())
                    .and_then(|()| finish_install(&mut s, Instant::now()));
                assert!(s.clients.0[&1].input_ready());
                assert!(!s.clients.0.contains_key(&2));
                assert!(s.r.stations.owned.is_empty());
                if uapsd {
                    assert_eq!(*s.r.io.async_stations.lock().unwrap(), [(SECOND, 1)]);
                    assert_eq!(*s.r.io.stations.borrow(), [(SECOND, false)]);
                }
                if matches!(errno, ENODEV | EIO | EPERM) {
                    assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
                    continue;
                }
                result?;
                let before = s.clients.0[&1].wireless(Instant::now()).input_reports;
                let input = gip::packet(0x20, 0, 2, &[1; 14]);
                s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
                assert_eq!(
                    s.clients.0[&1].wireless(Instant::now()).input_reports,
                    before + 1
                );
                s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
                finish_install(&mut s, Instant::now())?;
                assert!(s.clients.0.contains_key(&2));
                assert!(s.r.io.changes.borrow().is_empty());
            }
        }
    }
    Ok(())
}

#[test]
fn isolation_preserves_unrelated_session_errors() -> io::Result<()> {
    for (other, shared, generic) in [
        (false, true, true),
        (false, false, true),
        (true, true, false),
        (true, false, false),
    ] {
        let mut r = connected_shared_card(false);
        r.shared = shared;
        if !generic {
            r.io.policy = RadioPolicy::REFERENCE;
            r.adaptive = None;
        }
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        if other {
            connect(&mut s, 1, FIRST, 1)?;
        }
        s.r.io.error.set(Some(EOPNOTSUPP));
        let result = s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now());
        assert_eq!(result.unwrap_err().raw_os_error(), Some(EOPNOTSUPP));
    }
    Ok(())
}

#[test]
fn saved_shared_poll_stalls_change_only_the_next_fresh_association() -> io::Result<()> {
    for (go, handoff) in [(false, false), (true, false), (true, true)] {
        let mut radio = connected_shared_card(go);
        if handoff {
            radio.shared = false;
            radio.scan = vec![36, 1];
            radio.adaptive = Some(Adaptive::new(Mode::Independent, FULL_TX, go, false, None));
        }
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 1)?;
        let guard = interface::Guard::default();
        if handoff {
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            s.r.peers.get_mut(&2).unwrap().before_hello =
                Some((Instant::now() - Duration::from_secs(3), 300));
            guard.transition(interface::Transition::Shared);
            s.confirm_channel(&guard);
            assert!(s.r.peers[&2].before_hello.is_none());
            s.remove(2, "test")?;
        }
        let mut now = Instant::now();
        for expected in [
            Tx::Fixed,
            Tx::Fixed,
            Tx::DriverRate,
            Tx::Fixed,
            Tx::Fixed,
            Tx::Fixed,
        ] {
            if let Some(c) = s.clients.0.get_mut(&2) {
                c.last_association = Instant::now() - Duration::from_secs(3);
            }
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
            assert_eq!(s.r.peers[&2].tx, Some(expected));
            for _ in 0..300 {
                now += Duration::from_millis(8);
                s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), now)?;
            }
            assert_eq!(s.r.peers[&2].tx, Some(expected));
            assert_eq!(
                s.r.io.rates.borrow().last(),
                Some(&(expected == Tx::DriverRate))
            );
            assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
            assert!(s.clients.0[&1].input_ready());
            assert!(s.r.io.changes.borrow().is_empty());
            if handoff {
                s.confirm_channel(&guard);
                assert!(guard.observations.lock().unwrap().is_empty());
            }
            assert!(!s.pair.accepts(now));
        }
    }
    Ok(())
}

#[test]
fn a_pending_saved_rate_comparison_cannot_change_a_new_invitation() -> io::Result<()> {
    for remove in [false, true] {
        let mut radio = connected_shared_card(false);
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
        let mut now = Instant::now();
        for attempt in 0..2 {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
            for _ in 0..300 {
                now += Duration::from_millis(8);
                s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
            }
            if remove || attempt == 0 {
                s.remove(1, "saved association ended")?;
            }
        }
        s.start_pairing(now)?;
        let until = s.pair.until;
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
        assert_eq!(s.pair.until, until);
        assert!(s.pair.accepts(now));
    }
    Ok(())
}

#[test]
fn short_interrupted_or_invited_polling_never_selects_another_rate() -> io::Result<()> {
    for scenario in 0..5 {
        let mut r = connected_shared_card(false);
        let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
        let mut now = Instant::now();
        if scenario == 0 {
            s.start_pairing(now)?;
        }
        for _ in 0..3 {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
            for i in 0..300 {
                if scenario == 1 && i == 150 {
                    now += Duration::from_millis(200);
                }
                if scenario == 2 && i == 150 {
                    s.r.io.error.set(Some(EBUSY));
                }
                now += Duration::from_millis(if scenario == 3 { 1 } else { 8 });
                s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
            }
            if scenario == 4 {
                let hello = hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]);
                s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), now)?;
            }
            s.remove(1, "test")?;
            assert_eq!(s.r.adaptive.as_ref().unwrap().select(FIRST, 36), Tx::Fixed);
        }
    }
    Ok(())
}

#[test]
fn shared_refusal_does_not_hide_failed_station_cleanup_or_reset_an_existing_slot() -> io::Result<()>
{
    use nix::libc::EIO;
    let mut r = connected_shared_card(true);
    assert!(r.associate(1, FIRST)?);
    let mut profile = preference(Tx::Uapsd, Reply::Ap);
    profile.go = true;
    profile.down = false;
    r.adaptive = Some(Adaptive::new(
        Mode::Share,
        FULL_TX,
        true,
        false,
        Some((SECOND, profile)),
    ));
    // Simulate an owned U-APSD entry transferred by the pairing path.
    r.stations.owned.insert(SECOND, 2);
    r.io.error.set(Some(EINVAL));
    r.io.station_error.set(Some(EIO));
    assert_eq!(
        r.associate(2, SECOND).unwrap_err().raw_os_error(),
        Some(EIO)
    );
    assert!(r.stations.owned.contains_key(&SECOND));
    assert!(!r.peers.contains_key(&2));
    assert!(r.associate(2, SECOND)?);
    r.peers.get_mut(&2).unwrap().polls = 17;
    r.io.error.set(Some(EOPNOTSUPP));
    assert_eq!(
        r.associate(2, SECOND).unwrap_err().raw_os_error(),
        Some(EOPNOTSUPP)
    );
    assert_eq!(r.peers[&2].polls, 17);
    assert!(r.stations.owned.contains_key(&SECOND));
    Ok(())
}

#[test]
fn shared_repeat_refusal_preserves_live_input() -> io::Result<()> {
    for go in [false, true] {
        for errno in [EBUSY, EINVAL, EOPNOTSUPP] {
            let mut radio = connected_shared_card(go);
            let mut s = Session::new(
                &mut radio,
                false,
                Instant::now(),
                Bonds::fixture([FIRST, SECOND]),
            );
            connect(&mut s, 1, FIRST, 1)?;
            s.expire_wifi(Instant::now())?;
            let before = s.clients.0[&1].wireless(Instant::now()).input_reports;

            // The first answer was submitted. A duplicate arrives before any poll or Hello.
            let now = Instant::now();
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
            let pending = s.clients.0[&2].link;
            s.r.io.error.set(Some(errno));
            let retry = now + Duration::from_millis(1);
            let result = s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), retry);
            assert!(result.is_ok(), "go={go}, errno={errno}, result={result:?}");
            assert!(s.clients.0[&2].link == pending);
            assert_eq!(s.r.peers[&2].polls, 0);

            let input = gip::packet(0x20, 0, 2, &[1; 14]);
            s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), retry)?;
            assert_eq!(s.clients.0[&1].wireless(retry).input_reports, before + 1);
        }
    }
    Ok(())
}

#[test]
fn peer_management_refusals_preserve_other_players_but_surface_radio_loss() -> io::Result<()> {
    for kind in [0, 0x20, 0x40] {
        for errno in [EINVAL, EOPNOTSUPP, nix::libc::ENODEV, nix::libc::EIO, EPERM] {
            let mut radio = connected_shared_card(true);
            let mut s = Session::new(
                &mut radio,
                false,
                Instant::now(),
                Bonds::fixture([FIRST, SECOND]),
            );
            connect(&mut s, 1, FIRST, 1)?;
            if kind != 0x40 {
                s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
            }
            if kind == 0 {
                // A repeat after the first poll takes the full admission path.
                s.r.peers.get_mut(&2).unwrap().polls = 1;
                s.clients.0.get_mut(&2).unwrap().last_association =
                    Instant::now() - Duration::from_secs(1);
            }
            s.r.io.error.set(Some(errno));
            let result = s.wifi_packet(&mut packet(SECOND, kind, &[0; 14]), Instant::now());
            assert!(s.r.io.error.get().is_none());
            if !matches!(errno, EINVAL | EOPNOTSUPP) {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
                continue;
            }
            result?;
            if kind == 0 {
                assert_eq!(s.r.peers[&2].polls, 1);
            }
            let before = s.clients.0[&1].wireless(Instant::now()).input_reports;
            let input = gip::packet(0x20, 0, 2, &[1; 14]);
            s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
            assert_eq!(
                s.clients.0[&1].wireless(Instant::now()).input_reports,
                before + 1
            );
        }
    }
    Ok(())
}

fn second_uapsd() -> Wifi<Recording> {
    let mut radio = connected_shared_card(false);
    let profile = Profile {
        down: false,
        ..preference(Tx::Uapsd, Reply::Ap)
    };
    radio.adaptive = Some(Adaptive::new(
        Mode::Share,
        FULL_TX,
        false,
        false,
        Some((SECOND, profile)),
    ));
    radio
}

#[test]
fn pending_station_cannot_cross_a_cancelled_invitation_or_suspend() -> io::Result<()> {
    for sleep in [false, true] {
        let mut radio = second_uapsd();
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST, SECOND]));
        connect(&mut s, 1, FIRST, 1)?;
        s.start_pairing(now)?;
        s.handle(Some(Event::Pair(SECOND)), now)?;
        assert!(s.bonds.invited(SECOND, now));
        s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
        assert!(s.r.stations.installing());
        if sleep {
            s.prepare_sleep()?;
        } else {
            s.end_pairing(status::PairingFeedback::Cancelled)?;
            assert!(s.bonds.admits(SECOND, now), "the older bond remains valid");
            finish_install(&mut s, now)?;
        }
        assert!(!s.r.stations.installing());
        assert!(!s.r.stations.owned.contains_key(&SECOND));
        assert_eq!(*s.r.io.stations.borrow(), [(SECOND, false)]);
        assert!(!s.clients.0.contains_key(&2));
        if !sleep {
            s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
            finish_install(&mut s, now)?;
            assert!(s.clients.0.contains_key(&2));
        }
    }
    Ok(())
}

#[test]
fn pending_station_does_not_block_input_or_admit_stale_requests() -> io::Result<()> {
    use nix::libc::{EIO, ENODEV};
    use std::sync::mpsc;
    for (error, cancelled, late) in [
        (None, false, false),
        (None, true, false),
        (None, false, true),
        (Some(EOPNOTSUPP), false, false),
        (Some(EEXIST), false, false),
        (Some(ETIMEDOUT), false, false),
        (Some(ENODEV), false, false),
        (Some(EIO), false, false),
        (Some(nix::libc::ENETDOWN), false, false),
        (Some(nix::libc::EACCES), false, false),
        (Some(ENOBUFS), false, false),
    ] {
        let mut radio = second_uapsd();
        let (started, requested) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        radio.stations.installer = Some(stations::Installer::start(
            "xax-station",
            move |(peer, aid)| {
                started.send((peer, aid)).unwrap();
                blocked.recv_timeout(Duration::from_secs(2)).unwrap();
                error.map_or(Ok(()), |e| Err(io::Error::from_raw_os_error(e)))
            },
        )?);
        let mut s = Session::new(
            &mut radio,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        connect(&mut s, 1, FIRST, 1)?;
        s.expire_wifi(Instant::now())?;
        let before = s.clients.0[&1].wireless(Instant::now()).input_reports;
        let now = Instant::now();
        s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
        let (peer, aid) = requested.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(peer, SECOND);
        s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
        s.complete_install(now)?;
        assert!(!s.clients.0.contains_key(&2));
        assert!(!s.r.stations.owned.contains_key(&SECOND));
        let input = gip::packet(0x20, 0, 2, &[1; 14]);
        s.wifi_packet(&mut encrypted(FIRST, 1, 3, &input), Instant::now())?;
        assert_eq!(
            s.clients.0[&1].wireless(Instant::now()).input_reports,
            before + 1
        );
        if cancelled {
            s.wifi_packet(&mut packet(SECOND, 0xa0, &[1, 0]), now)?;
        }
        release.send(()).unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        let result = finish_install(&mut s, if late { end } else { now });
        assert!(requested.try_recv().is_err());
        if matches!(
            error,
            Some(ETIMEDOUT | ENODEV | EIO | nix::libc::ENETDOWN | nix::libc::EACCES | ENOBUFS)
        ) {
            assert_eq!(result.unwrap_err().raw_os_error(), error);
            assert!(!s.r.stations.owned.contains_key(&SECOND));
            continue;
        }
        result?;
        let expected = !late && !cancelled && error.is_none();
        assert_eq!(
            s.r.stations.owned.get(&SECOND).copied(),
            expected.then_some(aid)
        );
        assert_eq!(
            s.clients.0.contains_key(&2),
            expected || error == Some(EOPNOTSUPP)
        );
        assert_eq!(
            s.r.io.stations.borrow().as_slice(),
            if late || cancelled {
                &[(SECOND, false)][..]
            } else {
                &[]
            }
        );
    }
    Ok(())
}

#[test]
fn unmeasured_intel_starts_with_driver_queues_and_can_recover() -> io::Result<()> {
    for mode in [Mode::Share, Mode::Independent, Mode::Dedicated(None)] {
        let policy = intel_card().card_policy(FULL_TX);
        let mut r = card(FULL_TX, None);
        r.io.policy = policy;
        r.adaptive = Some(Adaptive::for_card(
            mode, policy, FULL_TX, false, false, None,
        ));
        r.shared = mode == Mode::Share;
        let mut now = Instant::now();
        let mut s = Session::new(&mut r, false, now, Bonds::fixture([FIRST, SECOND]));
        for expected in [Tx::Uapsd, Tx::Uapsd, Tx::DriverRate] {
            if let Some(c) = s.clients.0.get_mut(&1) {
                c.last_association = Instant::now() - Duration::from_secs(3);
            }
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
            assert_eq!(s.r.peers[&1].tx, Some(expected));
            assert_eq!(s.r.peers[&1].delivery, expected.delivery());
            assert_eq!(
                s.r.stations.owned.contains_key(&FIRST),
                expected == Tx::Uapsd
            );
            for _ in 0..270 {
                now += Duration::from_millis(8);
                s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
            }
            assert_eq!(s.r.peers[&1].tx, Some(expected));
        }
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
        s.r.io.station_error.set(Some(EOPNOTSUPP));
        s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
        assert_eq!(s.r.peers[&2].tx, Some(Tx::DriverRate));
        assert!(s.r.stations.owned.is_empty());
    }
    Ok(())
}

#[test]
fn repeated_association_without_poll_only_reorders_an_idle_dedicated_scan() -> io::Result<()> {
    for mode in [
        Mode::Share,
        Mode::Independent,
        Mode::Dedicated(Some(36)),
        Mode::Dedicated(None),
    ] {
        let mut r = card(FULL_TX, None);
        r.adaptive = Some(Adaptive::new(mode, FULL_TX, false, false, None));
        let now = Instant::now();
        let mut s = Session::new(&mut r, false, now, Bonds::fixture([FIRST]));
        for _ in 0..3 {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        }
        assert!(s.r.io.changes.borrow().is_empty());
        assert_eq!(s.r.channel(), 36);
        assert_eq!(s.r.scan[1] == 1, mode == Mode::Dedicated(None));
    }
    Ok(())
}

#[test]
fn calibrated_gameplay_only_affects_the_verified_controller_after_setup() -> io::Result<()> {
    use calibration::{Pace, Play};
    let play = Play {
        pace: Pace::Short,
        driver_rate: Some(true),
    };
    let profile = Profile {
        play,
        ..preference(Tx::Fixed, Reply::Ap)
    };
    // The normal second Identify copy may already use a driver rate.
    // A saved gameplay preference must leave every setup submission intact.
    let mut baseline = card(FULL_TX, None);
    connect(
        &mut Session::new(
            &mut baseline,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        ),
        1,
        FIRST,
        1,
    )?;
    let mut r = card(FULL_TX, Some(profile));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    assert_eq!(s.r.io.rates, baseline.io.rates);
    connect(&mut s, 2, SECOND, 2)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    assert_eq!(s.r.peers[&1].play, Play::default());
    s.confirm_channel(&interface::Guard::default());
    for (slot, mac, ms, driver) in [(1, FIRST, 30, true), (2, SECOND, 62, false)] {
        let before = s.r.io.frames.borrow().len();
        s.wifi_packet(&mut packet(mac, 0x11c8, &[1, 0]), now)?;
        let peer = &s.r.peers[&slot];
        assert_eq!(peer.tx, Some(Tx::Fixed));
        assert!(peer.meter.is_none());
        assert_eq!(peer.next_empty, Some(now + Duration::from_millis(ms)));
        assert_eq!(s.r.io.rates.borrow().last(), Some(&driver));
        s.wifi_packet(
            &mut packet(mac, 0x11c8, &[1, 0]),
            now + Duration::from_millis(ms - 1),
        )?;
        assert_eq!(s.r.io.frames.borrow().len(), before + 1);
    }
    Ok(())
}

#[test]
fn timing_sweep_requires_input_and_a_fresh_reconnect_and_never_changes_setup() -> io::Result<()> {
    use calibration::{Pace, Play};
    let mut r = card(FULL_TX, None);
    r.adaptive = None;
    r.diagnostic = true;
    r.calibrate = true;
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    let expected = Play {
        pace: Pace::Short,
        driver_rate: None,
    };
    for reconnect in [false, true] {
        connect(&mut s, 1, FIRST, 1)?;
        let start = Instant::now();
        s.expire_wifi(start)?;
        use diagnose::tests::Goal;
        let mut advance = diagnose::tests::progress(
            start,
            if reconnect {
                Goal::Reconnect
            } else {
                Goal::Saved
            },
        );
        let events = diagnose::tests::events(|| {
            assert!(!advance(&mut s, start));
            let mut now = start;
            let windows: &[u64] = if reconnect {
                assert_eq!(s.r.peers[&1].play, expected);
                &[8]
            } else {
                assert!(s.r.peers[&1].meter.is_none());
                now += Duration::from_secs(12);
                assert!(!advance(&mut s, now));
                &[10, 8, 10, 8, 8]
            };
            let mut pn = 2;
            for (index, &ms) in windows.iter().enumerate() {
                // The recording pad uses real time for movement. Supply
                // motion on our simulated clock while driving real packets.
                s.r.peers
                    .get_mut(&1)
                    .unwrap()
                    .meter
                    .as_mut()
                    .unwrap()
                    .motion(true, Some(50));
                for _ in 0..4000 / ms {
                    pn += 1;
                    let data = gip::packet(0x20, 0, (pn % 255 + 1) as u8, &[0; 14]);
                    now += Duration::from_millis(ms);
                    s.wifi_packet(&mut encrypted(FIRST, 1, pn, &data), now)?;
                }
                assert_eq!(advance(&mut s, now), index + 1 == windows.len());
            }
            Ok(())
        })?;
        assert_eq!(events.iter().filter(|e|matches!(e,Evidence::Pacing { selected:true, sample } if sample.play == expected)).count(),1);
        assert_eq!(s.r.peers[&1].play, expected);
        assert!(s.r.peers[&1].meter.is_none());
        assert!(s.r.io.changes.borrow().is_empty());
        s.remove(1, "reconnect")?;
        s.r.trial_play = expected;
    }
    Ok(())
}

#[test]
fn disabling_delivery_comparisons_leaves_pairing_and_timing_independent() -> io::Result<()> {
    let mut policy = RadioPolicy::CARD;
    policy.adapt.delivery = false;
    let play = calibration::Play {
        pace: calibration::Pace::Long,
        driver_rate: None,
    };
    let profile = Profile {
        play,
        ..preference(Tx::Fixed, Reply::Monitor)
    };
    let a = Adaptive::for_card(
        Mode::Dedicated(None),
        policy,
        FULL_TX,
        false,
        true,
        [(FIRST, profile)],
    );
    assert_eq!(a.reply(FIRST, 36), Reply::Monitor);
    assert_eq!(a.play(FIRST, 36, Tx::Fixed), play);
    let mut r = card(FULL_TX, None);
    r.io.policy = policy;
    r.adaptive = Some(a);
    let mut s = Session::new(&mut r, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&interface::Guard::default());
    assert_eq!(s.r.peers[&1].tx, None);
    assert_eq!(s.r.peers[&1].play, play);
    policy.adapt.delivery = true;
    policy.adapt.timing = false;
    policy.adapt.pairing = false;
    let a = Adaptive::for_card(
        Mode::Dedicated(None),
        policy,
        FULL_TX,
        false,
        true,
        [(FIRST, profile)],
    );
    assert_eq!(a.reply(FIRST, 36), Reply::Ap);
    assert_eq!(a.play(FIRST, 36, Tx::Fixed), calibration::Play::default());
    Ok(())
}

#[test]
fn idle_scan_skips_a_refused_beacon_without_extending_pairing() -> io::Result<()> {
    for mode in [Mode::Independent, Mode::Dedicated(None)] {
        for pairing in [false, true] {
            let mut r = card(FULL_TX, None);
            r.adaptive = Some(Adaptive::new(mode, FULL_TX, false, false, None));
            let start = Instant::now() - Duration::from_secs(16);
            let mut s = Session::new(&mut r, false, start, Bonds::fixture([FIRST]));
            if pairing {
                s.start_pairing(start)?;
            } else {
                s.pair.reconnect_scan(start, ReconnectChannel::Candidate);
            }
            let deadline = s.pair.until;
            s.r.io.tune_error.set(Some(EINVAL));
            s.tick()?;
            assert_eq!(*s.r.io.changes.borrow(), [(40, pairing), (1, pairing)]);
            assert_eq!(s.r.channel(), 1);
            assert_eq!(s.r.scan, [36, 1]);
            assert_eq!(s.pair.until, deadline);
            assert_eq!(s.pair.opened_at.is_some(), pairing);
            s.r.next_channel(pairing)?;
            assert_eq!(s.r.channel(), 36);
        }
    }
    Ok(())
}

#[test]
fn scan_recovery_requires_a_definite_refusal_and_a_fresh_legal_alternative() {
    use interface::{beacon_error, restart_scan};
    let refused = |ch| beacon_error(ch, io::Error::from_raw_os_error(EINVAL));
    for allowed in [vec![40], vec![36, 40], vec![36, 40, 1]] {
        let mut attempts = vec![];
        let result = restart_scan(
            40,
            &[36, 40, 1],
            |ch| {
                attempts.push(ch);
                Err(refused(ch))
            },
            || Ok(allowed.clone()),
        );
        assert!(result.is_err());
        assert_eq!(
            attempts,
            match allowed.len() {
                1 => vec![40],
                2 => vec![40, 36],
                _ => vec![40, 1],
            }
        );
    }
    let error = restart_scan(
        40,
        &[36, 40, 1],
        |ch| Err(refused(ch)),
        || Err(station_changed()),
    )
    .unwrap_err();
    assert!(is_station_change(&error));
    for error in [
        io::Error::from_raw_os_error(EINVAL),
        beacon_error(40, io::Error::from_raw_os_error(ETIMEDOUT)),
    ] {
        let mut failure = Some(error);
        assert!(
            restart_scan(
                40,
                &[36, 40, 1],
                |_| Err(failure.take().unwrap()),
                || panic!()
            )
            .is_err()
        );
    }
    for (adaptive, directed) in [(false, false), (true, true)] {
        let mut r = card(FULL_TX, None);
        if !adaptive {
            r.adaptive = None;
        }
        r.io.tune_error.set(Some(EINVAL));
        let result = if directed {
            r.tune(40, false)
        } else {
            r.next_channel(false)
        };
        assert!(result.is_err());
        assert_eq!(r.channel(), 36);
        assert_eq!(*r.io.changes.borrow(), [(40, false)]);
    }
}

#[test]
fn unpair_discards_only_the_forgotten_controllers_delivery_settings() -> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-unpair-XXXXXX")?;
    let now = Instant::now();
    let mut bonds = Bonds::load(&dir, AP)?;
    let bond = Bonds::fixture([FIRST]).credential(FIRST).unwrap();
    bonds.invite(FIRST, now);
    assert!(bonds.authorize(FIRST, bond, now)?);
    let preferred = preference(Tx::Uapsd, Reply::Monitor);
    let mut radio = card(FULL_TX, None);
    let mut adaptive = Adaptive::new(
        Mode::Dedicated(None),
        FULL_TX,
        false,
        true,
        [(FIRST, preferred), (SECOND, preferred)],
    )
    .with_cooling(vec![(
        FIRST,
        preference(Tx::Fixed, Reply::Ap),
        now + Duration::from_secs(60),
    )]);
    for peer in [FIRST, SECOND] {
        adaptive.success(
            peer,
            36,
            Tx::Uapsd,
            Default::default(),
            Some(Reply::Monitor),
            1,
        );
        adaptive.observe(
            peer,
            36,
            Tx::Fixed,
            Default::default(),
            adaptive::Outcome::Failed,
        );
    }
    radio.adaptive = Some(adaptive);
    radio.delivery.confirmed = Some((FIRST, 36, Reply::Monitor));
    let mut s = Session::new(&mut radio, false, now, bonds);
    let mut reply = Vec::new();
    s.adapter_command("unpair 7e0203040506", now, &mut reply)?;
    assert_eq!(reply, b"OK Unpaired 7e0203040506");
    assert!(!s.bonds.admits(FIRST, now));
    assert!(s.r.delivery.confirmed.is_none());
    let settings = s.r.adaptive.as_ref().unwrap();
    assert_eq!(settings.feedback.len(), 1);
    assert_eq!(settings.feedback[0].peer, SECOND);
    assert_eq!(settings.select(SECOND, 36), Tx::Uapsd);
    assert_eq!(settings.reply(SECOND, 36), Reply::Monitor);
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    assert!(s.bonds.invited(FIRST, now));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    assert!(s.bonds.paired().is_empty());
    assert_eq!(s.r.io.monitor_retries.get(), 0);
    assert_eq!(s.r.peers[&1].tx, Some(Tx::Fixed));
    std::fs::remove_dir_all(dir)
}
