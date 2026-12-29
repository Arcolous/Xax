// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

fn queued_radio() -> Wifi<Recording> {
    let io = Recording {
        policy: intel_card().card_policy(FULL_TX),
        ..Recording::default()
    };
    let mut radio = Wifi::new(AP, vec![161, 36], io);
    radio.pairing_support = pairing::Support::select(Mode::Dedicated(None), FULL_TX);
    radio
}

#[test]
fn pairing_hint_transfers_only_to_the_admitted_controller() -> io::Result<()> {
    let now = Instant::now();
    let mut radio = queued_radio();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    assert!(s.r.stations.owned.is_empty());
    s.start_pairing(now)?;
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    assert!(!s.bonds.admits(FIRST, now));
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), now)?;
    for _ in 0..2 {
        s.wifi_packet(&mut power_on_request(FIRST), now)?;
    }
    assert!(s.r.stations.hint.is_none());
    assert!(s.bonds.paired().is_empty());
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
    s.wifi_packet(&mut pairing_status(FIRST, 0, true), now)?;
    assert_eq!(s.r.stations.owned.len(), 1);
    s.remove(1, "test")?;
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
    Ok(())
}

#[test]
fn association_releases_only_newly_owned_stations_on_failure() -> io::Result<()> {
    use nix::libc::{EBUSY, EEXIST, ENOENT, ENOSPC, ETIMEDOUT};
    let mut radio = queued_radio();
    for errno in [EEXIST, ENOSPC] {
        radio.io.station_error.set(Some(errno));
        assert!(!radio.associate(1, FIRST)?);
    }
    radio.io.station_error.set(Some(ETIMEDOUT));
    assert_eq!(
        radio.associate(1, FIRST).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    assert!(radio.stations.owned.is_empty() && radio.io.frames.borrow().is_empty());
    assert_eq!(*radio.io.stations.borrow(), [(FIRST, true); 3]);
    radio.io.error.set(Some(EBUSY));
    assert!(!radio.associate(1, FIRST)?);
    assert!(radio.stations.owned.is_empty());
    assert_eq!(radio.io.stations.borrow().last(), Some(&(FIRST, false)));
    assert!(radio.associate(1, FIRST)?);
    radio.io.error.set(Some(EBUSY));
    assert!(!radio.associate(1, FIRST)?);
    assert_eq!(radio.peers[&1].mac, FIRST);
    assert_eq!(radio.stations.owned[&FIRST], 1);
    radio.io.station_error.set(Some(ENOENT));
    radio.remove(1)?;
    assert!(radio.stations.owned.is_empty());
    Ok(())
}

#[test]
fn uapsd_queues_identify_at_hello_and_leaves_nulls_to_the_driver() -> io::Result<()> {
    let mut radio = queued_radio();
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    let mut msg = packet(FIRST, 0x1188, &hello(0, 0x045e, 0x02d1, [1, 1, 279, 2]));
    s.wifi_packet(&mut msg, now)?;
    assert_eq!(
        &s.r.io.frames.borrow()[1][22..],
        &[0, 0, 6, 0, 4, SYSTEM, 1, 0]
    );
    msg[9] |= 8;
    s.wifi_packet(&mut msg, now)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    assert_eq!(s.r.peers[&1].pending.borrow().len(), 1);
    s.r.peers.get_mut(&1).unwrap().acknowledge_identify(0, 1);
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    s.remove(1, "test")?;
    assert!(s.r.stations.owned.is_empty());
    Ok(())
}

#[test]
fn uapsd_unpair_keeps_the_station_but_releases_the_slot_until_delivery() -> io::Result<()> {
    let mut radio = queued_radio();
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, FIRST, 1)?;
    s.bonds = Bonds::fixture([SECOND]);
    s.disconnect_unpaired(FIRST, "unpaired")?;
    assert!(s.r.peers.is_empty());
    connect(&mut s, 1, SECOND, 2)?;
    assert_ne!(s.r.stations.owned[&FIRST], s.r.stations.owned[&SECOND]);
    s.r.io.frames.borrow_mut().clear();
    poll(&mut s, FIRST)?;
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    assert_eq!(s.r.stations.owned.len(), 2);
    s.expire_wifi(Instant::now() + Duration::from_millis(300))?;
    assert!(s.r.stations.power_offs.is_empty());
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    assert_eq!(
        *s.r.io.stations.borrow(),
        [(FIRST, true), (SECOND, true), (FIRST, false)]
    );
    assert!(s.clients.0[&1].connected());
    Ok(())
}

#[test]
fn uapsd_suspend_waits_for_the_trigger_after_power_off() -> io::Result<()> {
    let mut radio = queued_radio();
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.prepare_sleep()?;
    drain(&mut s, 1)?;
    let sent = s.r.io.frames.borrow().len();
    assert!(s.wake_ready().is_err());
    s.sleep_packet(&mut packet(FIRST, 0x19c8, &[1, 0]), Instant::now())?;
    assert!(s.wake_ready().is_err());
    s.sleep_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), sent);
    s.wake_ready()
}

#[test]
fn uapsd_retune_discards_the_old_ap_queue_only_after_success() -> io::Result<()> {
    let mut radio = queued_radio();
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    s.bonds = Bonds::fixture([]);
    s.disconnect_unpaired(FIRST, "unpaired")?;
    assert!(s.r.stations.power_offs.contains_key(&FIRST));
    s.r.io.tune_error.set(Some(nix::libc::EBUSY));
    assert!(s.r.tune(36, false).is_err());
    assert!(s.r.stations.owned.contains_key(&FIRST));
    assert!(s.r.stations.power_offs.contains_key(&FIRST));
    s.r.tune(36, false)?;
    assert!(s.r.stations.owned.is_empty());
    assert!(s.r.stations.power_offs.is_empty());
    let sent = s.r.io.frames.borrow().len();
    poll(&mut s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().len(), sent);
    Ok(())
}

#[test]
fn uapsd_suspend_drain_cannot_forget_a_failed_removal() -> io::Result<()> {
    let mut radio = queued_radio();
    assert!(radio.associate(1, FIRST)?);
    assert!(radio.associate(2, SECOND)?);
    radio.io.station_error.set(Some(nix::libc::EBUSY));
    assert!(radio.stations.drain(&radio.io).is_err());
    assert_eq!(radio.stations.owned.len(), 2);
    radio.stations.drain(&radio.io)?;
    assert!(radio.stations.owned.is_empty());
    assert_eq!(
        *radio.io.stations.borrow(),
        [
            (FIRST, true),
            (SECOND, true),
            (FIRST, false),
            (FIRST, false),
            (SECOND, false)
        ]
    );
    Ok(())
}

#[test]
fn other_intel_cards_keep_their_uapsd_station_while_waiting_for_hello() -> io::Result<()> {
    let mut radio = queued_radio();
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 14, false), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 15, false), now)?;
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    let later = now + Duration::from_secs(2);
    let peer = s.r.peers.get_mut(&1).unwrap();
    peer.polls = 252;
    peer.last_seen = later;
    s.expire_wifi(later)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), later)?;
    assert!(s.r.stations.owned.contains_key(&FIRST));
    assert_eq!(s.r.peers[&1].delivery, ControllerDelivery::DriverUapsd);
    assert_eq!(s.r.delivery.sent, 2);
    Ok(())
}
