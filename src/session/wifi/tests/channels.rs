// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn a_saved_probe_defers_the_idle_scan_without_opening_pairing() -> io::Result<()> {
    let start = Instant::now() - Duration::from_secs(3);
    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([FIRST]));
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), Instant::now())?;
    s.tick()?;
    assert_eq!(s.r.channel(), 36);
    assert!(!s.pair.accepts(Instant::now()));
    assert_eq!(s.r.io.frames.borrow().len(), 1);
    Ok(())
}

#[test]
fn a_rejected_probe_does_not_pin_the_idle_scan() -> io::Result<()> {
    let start = Instant::now() - Duration::from_secs(3);
    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([FIRST]));
    s.r.io.error.set(Some(nix::libc::ENOBUFS));
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), Instant::now())?;
    s.tick()?;
    assert_eq!(s.r.channel(), 44);
    assert!(s.r.io.frames.borrow().is_empty());
    Ok(())
}

#[test]
fn button_and_command_start_on_preferred_channel_during_idle_scan() -> io::Result<()> {
    for button in [true, false] {
        let mut radio = Wifi::new(AP, vec![48, 1], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([SECOND]));
        s.r.next_channel(false)?;
        assert_eq!(s.r.channel(), 1);
        let now = Instant::now();
        if button {
            s.handle(Some(Event::Button), now)?;
        } else {
            s.adapter_command("pair", now, Vec::new())?;
        }
        assert_eq!(s.r.channel(), 48);
        assert_eq!(s.pair.next_scan, Some(now + Duration::from_secs(15)));
        assert_eq!(s.pair.until, now + Duration::from_secs(60));
        assert_eq!(*s.r.io.beacons.borrow(), [true]);
    }
    Ok(())
}

#[test]
fn directed_probes_advertise_the_open_window_without_admitting_a_controller() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![40, 6], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([SECOND]));
    let mut probe = packet(FIRST, 0x40, &[]);
    s.wifi_packet(&mut probe, Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.handle(Some(Event::Button), Instant::now())?;
    let deadline = s.pair.until;
    for mac in [FIRST, SECOND] {
        let next_scan = s.pair.next_scan;
        s.wifi_packet(&mut packet(mac, 0x40, &[]), Instant::now())?;
        if mac == FIRST {
            assert_eq!(s.pair.next_scan, next_scan);
        }
        let frames = s.r.io.frames.borrow();
        let response = frames.last().unwrap();
        assert_eq!(response[0], 0x50);
        assert_eq!(&response[4..10], &mac);
        assert_eq!(&response[24..], &wire::beacon_frame(AP, 40, true)[24..]);
    }
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), Instant::now())?;
    assert!(s.r.peers.is_empty());
    assert!(!s.bonds.admits(FIRST, Instant::now()));
    assert_eq!(s.pair.until, deadline);
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
    let count = s.r.io.frames.borrow().len();
    s.wifi_packet(&mut probe, Instant::now())?;
    assert_eq!(s.r.io.frames.borrow().len(), count);
    Ok(())
}

#[test]
fn idle_scan_preserves_pairing_and_stays_put_with_active_peers() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 44, 1], Recording::default());
    assert!(radio.tune(6, false).is_err());
    assert!(radio.io.changes.borrow().is_empty());
    radio.next_channel(false)?;
    assert_eq!(radio.channel(), 44);
    radio.next_channel(true)?;
    radio.associate(1, FIRST)?;
    radio.next_channel(true)?;
    radio.restore_preferred_channel()?;
    assert_eq!(radio.channel(), 1);
    radio.remove(1)?;
    radio.restore_preferred_channel()?;
    assert_eq!(radio.channel(), 36);
    assert_eq!(
        &*radio.io.changes.borrow(),
        &[(44, false), (1, true), (36, false)]
    );
    Ok(())
}

#[test]
fn queued_requests_from_the_previous_channel_cannot_stop_a_scan() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 1], Recording::default());
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([SECOND]));
    s.start_pairing(now)?;
    s.r.next_channel(true)?;
    let request = |mhz: u16, packet: Vec<u8>| {
        // FLAGS precedes a two-byte aligned CHANNEL and a signed signal.
        let mut frame = vec![0, 0, 15, 0, 0x2a, 0, 0, 0, 0, 0];
        frame.extend(mhz.to_le_bytes());
        frame.extend([0, 0, (-42i8) as u8]);
        frame.extend_from_slice(&packet[8..]);
        frame
    };
    let next = s.pair.next_scan;
    for old in [
        packet(SECOND, 0x40, &[]),
        packet(SECOND, 0, &[0; 14]),
        packet(FIRST, 0x70, &[0x70, 1]),
    ] {
        s.wifi_packet(&mut request(5180, old), now)?;
    }
    assert_eq!(s.pair.next_scan, next);
    assert!(s.pair.candidate.is_none());
    assert!(s.r.peers.is_empty());
    assert!(s.r.io.frames.borrow().is_empty());
    let mut current = request(2412, packet(FIRST, 0x70, &[0x70, 1]));
    assert_eq!(
        frames::parse(&mut current, AP, MonitorLayout::Reference)
            .unwrap()
            .signal,
        Some(-42)
    );
    s.wifi_packet(&mut current, now)?;
    assert_eq!(s.pair.candidate, Some(FIRST));
    Ok(())
}

#[test]
fn dedicated_pairing_scan_releases_the_hint_and_uses_the_new_bands_rates() -> io::Result<()> {
    use pairing::Support;
    let mode = Mode::Dedicated(None);
    let scan = mode.scan_order(vec![36, 1, 44], 36);
    let mut radio = Wifi::new(AP, scan, Recording::default());
    radio.pairing_support = Support::select(
        mode,
        TxCapabilities {
            new_station: true,
            basic_rates: [false, true],
            ..TxCapabilities::default()
        },
    );
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    let deadline = s.pair.until;
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    assert_eq!(s.r.stations.hint, Some(FIRST));
    s.pair.next_scan = Some(now);
    s.tick()?;
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
    assert_eq!(s.r.stations.hint, None);
    assert_eq!(s.r.channel(), 1);
    assert_eq!(s.r.pairing_support(), Support::ApOnly);
    assert_eq!(s.pair.until, deadline);
    assert!(s.pair.accepts(now));
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
    assert_eq!(s.r.io.monitor_retries.get(), 0);
    assert_eq!(s.pair.candidate, Some(FIRST));
    assert!(s.pair.next_scan.is_none());
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert_eq!(s.r.pairing_support(), Support::Station);
    assert_eq!(*s.r.io.changes.borrow(), [(1, true), (36, false)]);
    Ok(())
}

#[test]
fn dedicated_scan_learns_on_the_card_without_changing_the_borrowed_profile() -> io::Result<()> {
    check_card_scan(Mode::Dedicated(None))
}

#[test]
fn disconnected_shared_scan_learns_without_changing_the_borrowed_profile() -> io::Result<()> {
    check_card_scan(Mode::Independent)
}

fn check_card_scan(mode: Mode) -> io::Result<()> {
    use std::fs;
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-scan-{}", crate::hex(&salt)));
    let card = [0x62, 0x45, 0xbd, 4, 5, 6];
    let mut bonds = Bonds::load(&dir, AP)?;
    let now = Instant::now();
    bonds.invite(FIRST, now);
    assert!(bonds.authorize(
        FIRST,
        Bonds::fixture([FIRST]).credential(FIRST).unwrap(),
        now
    )?);
    let profile = dir.join(crate::hex(&AP));
    let before = fs::read(&profile)?;
    let hint = if mode == Mode::Independent { 40 } else { 6 };
    saved::Channel::load(&bonds, AP).remember(hint);
    let mut scan = mode.scan_order(vec![36, 1, 40, 6], 36);
    let (writer, first) =
        saved::Channel::prepare(mode, Start::Automatic, &mut scan, &bonds, card, AP);
    assert_eq!(first, Some(ReconnectChannel::Confirmed));
    let other = if hint == 40 { 6 } else { 40 };
    assert_eq!(scan, [hint, 36, 1, other]);
    let mut writer = writer.unwrap();
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let start = now - Duration::from_secs(16);
    let mut s = Session::new(&mut radio, false, start, bonds);
    s.pair.reconnect_scan(start, first.unwrap());
    assert_eq!(s.pair.next_scan, Some(start + Duration::from_secs(15)));
    s.tick()?;
    assert_eq!(*s.r.io.changes.borrow(), [(36, false)]);
    assert!(!s.snapshot(now).pairing);
    assert!(s.snapshot(now).channel_optimization.is_some());
    let guard = interface::Guard::default();
    s.confirm_channel(&guard);
    writer.remember(guard.confirmed_channel.load(Ordering::Relaxed));
    assert!(!s.bonds.channel_path(card).exists());
    connect(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    writer.remember(guard.confirmed_channel.load(Ordering::Relaxed));
    assert!(s.pair.next_scan.is_none());
    assert_eq!(s.r.scan, [36, hint, 1, other]);
    assert_eq!(saved::Channel::load(&s.bonds, card).last, Some(36));
    assert_eq!(saved::Channel::load(&s.bonds, AP).last, Some(hint));
    assert_eq!(fs::read(&profile)?, before);
    assert_eq!(saved::automatic(&dir, card)?, AP);
    // Once the station connects its channel takes priority over both hints.
    let mut connected = Mode::Share.scan_order(vec![36, 6, 161], 161);
    let (writer, first) = saved::Channel::prepare(
        Mode::Share,
        Start::Automatic,
        &mut connected,
        &s.bonds,
        card,
        AP,
    );
    assert!(writer.is_none() && first.is_none());
    assert_eq!(connected, [161]);
    for start in [Start::Automatic, Start::Saved, Start::TestWake] {
        let mut scan = mode.scan_order(vec![36, 1, 6], 36);
        let (writer, first) = saved::Channel::prepare(mode, start, &mut scan, &s.bonds, card, AP);
        assert_eq!(writer.is_some(), start == Start::Automatic);
        assert_eq!(first, Some(ReconnectChannel::Confirmed));
        assert_eq!(scan[0], 36);
        assert_eq!(scan.len(), if start == Start::TestWake { 1 } else { 3 });
    }
    // A regulatory change can rule out either hint, or both.
    for (mut scan, channel, dwell) in [
        (vec![44, hint], hint, ReconnectChannel::Confirmed),
        (vec![44, 11], 44, ReconnectChannel::Candidate),
    ] {
        let (writer, first) =
            saved::Channel::prepare(mode, Start::Saved, &mut scan, &s.bonds, card, AP);
        assert!(writer.is_none());
        assert_eq!(first, Some(dwell));
        assert_eq!(scan[0], channel);
    }
    fs::remove_dir_all(dir)
}

#[test]
fn only_completed_protected_discovery_can_replace_the_receivers_preference() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36, 1, 44], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    let confirmed = &guard.confirmed_channel;
    s.r.next_channel(false)?;
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 0);
    begin_protected_discovery(&mut s, 1, FIRST, 7)?;
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 0);
    drain(&mut s, 1)?;
    let identify = gip::packet(4, SYSTEM, 2, &metadata::SAMPLE);
    s.wifi_packet(&mut encrypted(FIRST, 7, 1, &identify), Instant::now())?;
    drain(&mut s, 1)?;
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 0);
    assert!(s.pair.next_scan.is_some());
    let input = gip::packet(0x20, 0, 1, &[0; 14]);
    s.wifi_packet(&mut encrypted(FIRST, 7, 2, &input), Instant::now())?;
    assert!(s.pair.next_scan.is_none());
    assert_eq!(s.r.scan, [36, 1, 44]);
    s.confirm_channel(&guard);
    assert_eq!(confirmed.load(Ordering::Relaxed), 1);
    assert_eq!(s.r.scan, [1, 36, 44]);
    assert_eq!(s.r.channel(), 1);
    assert!(s.pair.next_scan.is_none());
    assert_eq!(*s.r.io.changes.borrow(), [(1, false)]);
    Ok(())
}

#[test]
fn repeated_timeouts_start_a_closed_scan_and_only_input_confirms_the_new_channel() -> io::Result<()>
{
    let scan = Mode::Dedicated(None).scan_order(vec![36, 1, 44], 36);
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    let saved = || guard.confirmed_channel.load(Ordering::Relaxed);
    for key in [1, 2] {
        connect(&mut s, 1, FIRST, key)?;
        s.confirm_channel(&guard);
        assert_eq!(saved(), 36);
        assert!(s.pair.next_scan.is_none());
        assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
        if key == 1 {
            assert!(s.r.io.changes.borrow().is_empty());
        }
    }
    let view = s.snapshot(Instant::now());
    assert_eq!(view.channel, Some(1));
    assert!(!view.pairing);
    assert_eq!(
        view.offline[0].history.recent_disconnects[0].channel,
        Some(36)
    );
    let change = view.channel_optimization.unwrap().last_change.unwrap();
    assert_eq!((change.from_channel, change.to_channel), (36, 1));
    assert_eq!(change.reason, status::ChannelReason::RepeatedLoss);
    assert_eq!(*s.r.io.changes.borrow(), [(1, false)]);
    s.confirm_channel(&guard);
    assert_eq!(saved(), 36);
    assert!(s.pair.reconnecting && s.pair.next_scan.is_some());
    connect(&mut s, 1, FIRST, 3)?;
    assert!(s.pair.next_scan.is_none());
    s.confirm_channel(&guard);
    assert_eq!(saved(), 1);
    assert_eq!(s.r.scan, [1, 36, 44]);
    assert_eq!(
        s.snapshot(Instant::now()).devices[0]
            .wireless
            .as_ref()
            .unwrap()
            .history
            .reconnects,
        2
    );
    Ok(())
}

#[test]
fn failed_dedicated_retune_never_reports_or_saves_a_switch() -> io::Result<()> {
    let scan = Mode::Dedicated(None).scan_order(vec![36, 1, 40], 36);
    let mut radio = Wifi::new(AP, scan, Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    let guard = interface::Guard::default();
    connect(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    connect(&mut s, 1, FIRST, 2)?;
    s.r.io.tune_error.set(Some(nix::libc::EBUSY));
    let err = s
        .expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ResourceBusy);
    assert_eq!(*s.r.io.changes.borrow(), [(1, false)]);
    let snapshot = s.snapshot(Instant::now());
    assert_eq!(snapshot.channel, Some(36));
    assert!(snapshot.channel_optimization.unwrap().last_change.is_none());
    assert!(s.pair.next_scan.is_none());
    s.confirm_channel(&guard);
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 36);
    Ok(())
}

#[test]
fn shared_scan_timing_covers_pairing_setup_and_play_but_excludes_read_only() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.shared = true;
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.passive = Some(Default::default());
    s.pair.close();
    let guard = interface::Guard::default();
    let playing = |s: &mut Session<Wifi<Recording>>| {
        s.confirm_channel(&guard);
        guard.playing.load(Ordering::Relaxed)
    };
    assert!(!playing(&mut s));
    s.start_pairing(Instant::now())?;
    assert!(playing(&mut s));
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert!(!playing(&mut s));
    begin_protected_discovery(&mut s, 1, FIRST, 1)?;
    assert!(playing(&mut s));
    s.remove(1, "incomplete setup")?;
    connect(&mut s, 1, FIRST, 2)?;
    s.read_only = true;
    assert!(!playing(&mut s));
    s.read_only = false;
    assert!(playing(&mut s));
    connect(&mut s, 2, SECOND, 3)?;
    s.remove(1, "controller reported inactive status")?;
    assert!(playing(&mut s));
    s.remove(2, "controller reported inactive status")?;
    assert!(!playing(&mut s));
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn same_channel_reconnect_keeps_live_controllers_and_only_scans_offline() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.shared = true;
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    s.passive = Some(Default::default());
    s.pair.close();
    let watch = std::sync::Arc::new(nm::StationWatch::new(nm::Handoff::SameChannel));
    let guard = interface::Guard::new(Some(watch.clone()));
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        connect(&mut s, slot, mac, slot)?;
    }
    s.confirm_channel(&guard);
    assert!(guard.playing.load(Ordering::Relaxed));
    assert_eq!(watch.live_channel(), Some(161));
    let associations = s.r.io.stations.borrow().clone();
    let beacons = s.r.io.beacons.borrow().clone();
    guard.transition(interface::Transition::Independent(
        Mode::Independent.scan_order(vec![36, 1, 161], 161),
    ));
    s.confirm_channel(&guard);
    assert_eq!(s.r.scan, [161, 36, 1]);
    assert!(!s.r.shared && s.passive.is_none() && s.optimizer.is_some());
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 161);
    assert!(s.pair.next_scan.is_none());
    for (slot, mac) in [(1, FIRST), (2, SECOND)] {
        let last = s.r.peers[&slot].last_seen;
        let now = last + Duration::from_millis(8);
        let input = gip::packet(0x20, 0, 2, &[0; 14]);
        s.wifi_packet(&mut encrypted(mac, slot, 2, &input), now)?;
        assert_eq!(s.r.peers[&slot].last_seen, last);
        s.wifi_packet(&mut encrypted(mac, slot, 3, &input), now)?;
        assert_eq!(s.r.peers[&slot].last_seen, now);
        assert!(s.clients.0[&slot].input_ready());
    }
    for pn in 4..=5 {
        guard.transition(interface::Transition::Shared);
        s.confirm_channel(&guard);
        assert!(s.r.shared && s.passive.is_some() && s.optimizer.is_none());
        assert_eq!(s.r.scan, [161]);
        assert_eq!(watch.live_channel(), Some(161));
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
        assert!(s.pair.next_scan.is_none());
        for (slot, mac) in [(1, FIRST), (2, SECOND)] {
            let last = s.r.peers[&slot].last_seen;
            let now = last + Duration::from_millis(8);
            let input = gip::packet(0x20, 0, pn, &[0; 14]);
            s.wifi_packet(&mut encrypted(mac, slot, u64::from(pn - 1), &input), now)?;
            assert_eq!(s.r.peers[&slot].last_seen, last);
            s.wifi_packet(&mut encrypted(mac, slot, u64::from(pn), &input), now)?;
            assert_eq!(s.r.peers[&slot].last_seen, now);
            assert!(s.clients.0[&slot].input_ready());
        }
        guard.transition(interface::Transition::Independent(vec![161, 36, 1]));
        s.confirm_channel(&guard);
        assert!(!s.r.shared && s.passive.is_none() && s.optimizer.is_some());
    }
    assert_eq!(*s.r.io.stations.borrow(), associations);
    assert_eq!(*s.r.io.beacons.borrow(), beacons);
    assert!(s.r.io.changes.borrow().is_empty());
    s.remove(2, "controller reported inactive status")?;
    for attempt in 0..2 {
        if attempt == 1 {
            connect(&mut s, 1, FIRST, 4)?;
        }
        s.confirm_channel(&guard);
        assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    }
    s.confirm_channel(&guard);
    assert_eq!(watch.live_channel(), None);
    assert_eq!(*s.r.io.changes.borrow(), [(36, false)]);
    assert!(s.pair.reconnecting);
    Ok(())
}

#[test]
fn shared_mode_measures_stable_and_stalled_windows_without_retuning() -> io::Result<()> {
    use status::ChannelQuality::{Degraded, Stable};
    let mut radio = Wifi::new(
        AP,
        Mode::Share.scan_order(vec![36, 1, 161], 161),
        Recording::default(),
    );
    radio.shared = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.passive = Some(Default::default());
    s.pair.close();
    connect(&mut s, 1, FIRST, 1)?;
    let start = Instant::now();
    let guard = interface::Guard::default();
    // Three clean windows of play, two with only polls, then two with
    // input again. All four later windows have the same 88 ms wake gap.
    for n in 0u64..=4375 {
        let now = start + Duration::from_millis(n * 8);
        if n % 25 == 1 && !(1875..3125).contains(&n) {
            let input = gip::packet(0x20, 0, (n / 25 + 2) as u8, &[0; 14]);
            s.wifi_packet(&mut encrypted(FIRST, 1, n / 25 + 3, &input), now)?;
        } else if n > 0 && (n < 1875 || !(20..30).contains(&(n % 625))) {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), now)?;
        }
        if n % 25 == 0 {
            assert!(!s.expire_wifi(now)?);
            s.sample_health(now);
            s.confirm_channel(&guard);
        }
        if n % 625 == 0 {
            let view = s.snapshot(now);
            let passive = view.passive_channel.unwrap();
            let completed = n / 625;
            assert_eq!(
                passive.windows,
                completed.min(3) + completed.saturating_sub(5)
            );
            let expected = match completed {
                0..=2 => None,
                3..=6 => Some(Stable),
                _ => Some(Degraded),
            };
            assert_eq!(passive.quality, expected);
            assert_eq!(guard.passive_quality(), expected);
            let rating = adaptive::quality(&s.clients.0[&1], 161);
            assert_eq!(
                rating,
                match completed {
                    3 => Some(true),
                    7 => Some(false),
                    _ => None,
                }
            );
            assert_eq!(adaptive::quality(&s.clients.0[&1], 36), None);
            assert_eq!(view.channel, Some(161));
            assert!(view.channel_optimization.is_none());
            assert!(s.pair.next_scan.is_none());
        }
    }
    let view = s.snapshot(start + Duration::from_secs(35));
    assert_eq!(view.passive_channel.unwrap().stalled_windows, 2);
    let history = &view.devices[0]
        .wireless
        .as_ref()
        .unwrap()
        .history
        .health_history;
    assert_eq!(history.len(), 7);
    for idle in &history[2..4] {
        assert_eq!(idle.report_hz, 0.);
        assert_eq!(idle.max_wake_interval_us, Some(88_000));
    }
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
    assert!(s.r.io.changes.borrow().is_empty());
    assert_eq!(view.connected, 1);
    Ok(())
}

#[test]
fn shared_link_losses_only_count_after_input_and_never_start_a_search() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    radio.shared = true;
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.passive = Some(Default::default());
    s.pair.close();
    begin_protected_discovery(&mut s, 1, FIRST, 1)?;
    assert!(!s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    connect(&mut s, 1, FIRST, 2)?;
    s.remove(1, "controller reported inactive status")?;
    assert_eq!(
        s.snapshot(Instant::now())
            .passive_channel
            .unwrap()
            .link_losses,
        0
    );
    for key in [3, 4] {
        connect(&mut s, 1, FIRST, key)?;
        assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
        let view = s.snapshot(Instant::now());
        let passive = view.passive_channel.unwrap();
        assert_eq!(passive.link_losses, u64::from(key - 2));
        assert_eq!(
            passive.quality,
            (key == 4).then_some(status::ChannelQuality::Degraded)
        );
        assert!(view.channel_optimization.is_none());
        assert!(s.pair.next_scan.is_none() && !view.pairing);
        assert!(s.r.io.changes.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn repeated_wake_gaps_do_not_switch_a_live_or_idle_controller_until_loss() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![44, 6], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    connect(&mut s, 1, FIRST, 1)?;
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    for n in 0..=1250 {
        if n != 0 && !(20..30).contains(&(n % 625)) {
            s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), at(n * 8))?;
        }
        if n % 25 == 0 {
            assert!(!s.expire_wifi(at(n * 8))?);
            s.sample_health(at(n * 8));
        }
    }
    let view = s.snapshot(at(10_000));
    let wireless = view.devices[0].wireless.as_ref().unwrap();
    assert_eq!(wireless.history.health_history.len(), 2);
    for sample in &wireless.history.health_history {
        assert_eq!(sample.report_hz, 0.);
        assert_eq!(sample.wake_hz, Some(123.));
        assert_eq!(sample.max_wake_interval_us, Some(88_000));
    }
    assert_eq!(wireless.wifi_polling.unwrap().max_us, 8000);
    assert!(s.r.io.changes.borrow().is_empty());
    assert!(s.expire_wifi(at(12_000))?);
    assert_eq!(*s.r.io.changes.borrow(), [(6, false)]);
    let change = s
        .snapshot(at(12_000))
        .channel_optimization
        .unwrap()
        .last_change
        .unwrap();
    assert_eq!(change.reason, status::ChannelReason::WakeGaps);
    // An unsuccessful search must still restore the original preference.
    s.pair.until = Instant::now();
    s.tick()?;
    assert_eq!(s.r.channel(), 44);
    assert!(s.pair.next_scan.is_none());
    Ok(())
}

#[test]
fn fixed_channels_pairing_other_players_and_setup_failures_never_arm_optimization() -> io::Result<()>
{
    for mode in [Mode::Share, Mode::Dedicated(Some(44))] {
        let mut scan = mode.scan_order(vec![36, 1, 44], 44);
        let bonds = Bonds::fixture([FIRST]);
        let (writer, first) =
            saved::Channel::prepare(mode, Start::Normal, &mut scan, &bonds, AP, AP);
        assert!(writer.is_none() && first.is_none());
        let mut radio = Wifi::new(AP, scan, Recording::default());
        radio.shared = mode == Mode::Share;
        let mut card = Session::new(&mut radio, false, Instant::now(), bonds);
        card.start_pairing(Instant::now())?;
        card.pair.next_scan = Some(Instant::now());
        card.tick()?;
        card.end_pairing(status::PairingFeedback::Cancelled)?;
        for key in [1, 2] {
            connect(&mut card, 1, FIRST, key)?;
            assert!(card.expire_wifi(Instant::now() + Duration::from_secs(3))?);
        }
        assert_eq!(card.r.channel(), 44);
        assert!(card.snapshot(Instant::now()).channel_optimization.is_none());
        assert!(card.r.io.changes.borrow().is_empty());
    }

    let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
    let trigger_test = Session::new(&mut radio, true, Instant::now(), Bonds::fixture([FIRST]));
    assert!(trigger_test.optimizer.is_none());
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    for key in [1, 2] {
        begin_protected_discovery(&mut s, 1, FIRST, key)?;
        assert!(!s.expire_wifi(Instant::now() + Duration::from_secs(3))?);
    }
    s.start_pairing(Instant::now())?;
    for key in [3, 4] {
        connect(&mut s, 1, FIRST, key)?;
        assert!(s.expire_wifi(Instant::now() + Duration::from_secs(3))?);
        assert!(s.pair.opened_at.is_some());
    }
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    connect(&mut s, 1, FIRST, 5)?;
    for key in [6, 7] {
        connect(&mut s, 2, SECOND, key)?;
        let later = Instant::now() + Duration::from_secs(3);
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[1, 0]), later)?;
        assert!(!s.expire_wifi(later)?);
        assert!(s.clients.0[&1].input_ready());
    }
    // The first eligible loss must still be a first loss.
    assert!(s.expire_wifi(s.r.peers[&1].last_seen + Duration::from_secs(2))?);
    assert!(s.r.io.changes.borrow().is_empty());
    assert!(s.pair.next_scan.is_none());
    Ok(())
}

#[test]
fn channel_storage_is_per_receiver_and_never_changes_a_bond() -> io::Result<()> {
    use std::{
        fs,
        os::unix::fs::{MetadataExt, symlink},
    };
    let mut salt = [0; 8];
    openssl::rand::rand_bytes(&mut salt)?;
    let dir = std::env::temp_dir().join(format!("xax-channels-{}", crate::hex(&salt)));
    let mut bonds = Bonds::load(&dir, AP)?;
    let other = [0x62, 2, 3, 4, 5, 6];
    let now = Instant::now();
    bonds.invite(FIRST, now);
    assert!(bonds.authorize(
        FIRST,
        Bonds::fixture([FIRST]).credential(FIRST).unwrap(),
        now
    )?);
    let profile = dir.join(crate::hex(&AP));
    let before = fs::read(&profile)?;
    let file = bonds.channel_path(AP);
    let mut hint = saved::Channel::load(&bonds, AP);
    assert!(hint.last.is_none());
    hint.remember(0);
    assert!(!file.exists());
    hint.remember(1);
    let inode = file.metadata()?.ino();
    assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
    hint.remember(1);
    assert_eq!(file.metadata()?.ino(), inode);
    let reloaded = Bonds::load(&dir, AP)?;
    assert_eq!(saved::Channel::load(&reloaded, AP).last, Some(1));
    assert_eq!(saved::Channel::load(&reloaded, other).last, None);
    hint.remember(165);
    assert_eq!(saved::Channel::load(&reloaded, AP).last, Some(165));
    assert_eq!(saved::select(&dir, [0x62; 6])?, AP);
    for bad in [
        "",
        "1\n2",
        "invalid",
        "256",
        "165\nextra",
        "1\n1234",
        "+1",
        "00001",
    ] {
        fs::write(&file, bad)?;
        assert!(saved::Channel::load(&reloaded, AP).last.is_none());
    }
    fs::remove_file(&file)?;
    symlink(&profile, &file)?;
    assert!(saved::Channel::load(&reloaded, AP).last.is_none());
    let tmp = file.with_added_extension("new");
    symlink(&profile, &tmp)?;
    hint.remember(36);
    assert_eq!(fs::read(&profile)?, before);
    fs::remove_file(&tmp)?;
    fs::hard_link(&profile, &tmp)?;
    hint.remember(44);
    assert_eq!(fs::read(&profile)?, before);
    fs::remove_dir_all(dir)
}

#[test]
fn disconnected_setup_can_defer_scans_but_cannot_claim_a_live_handoff() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
    s.pair.close();
    let watch = Arc::new(nm::StationWatch::new(nm::Handoff::SameChannel));
    let guard = interface::Guard::new(Some(watch.clone()));
    s.confirm_channel(&guard);
    assert!(!guard.offline_setup.load(Ordering::Relaxed));
    begin_protected_discovery(&mut s, 1, FIRST, 1)?;
    s.confirm_channel(&guard);
    assert!(guard.offline_setup.load(Ordering::Relaxed));
    assert_eq!(watch.live_channel(), None);
    s.read_only = true;
    s.confirm_channel(&guard);
    assert!(!guard.offline_setup.load(Ordering::Relaxed));
    s.read_only = false;
    guard.transition(interface::Transition::Shared);
    s.confirm_channel(&guard);
    assert!(!guard.offline_setup.load(Ordering::Relaxed));
    assert!(guard.playing.load(Ordering::Relaxed));
    Ok(())
}

fn audio_session(
    radio: &mut Wifi<Recording>,
    now: Instant,
) -> io::Result<Session<'_, Wifi<Recording>>> {
    radio.audio_channels = Some(Box::new(audio_channels::Learning::new(Mode::Independent)));
    let mut s = Session::new(radio, false, now, Bonds::fixture([FIRST, SECOND]));
    connect(&mut s, 1, FIRST, 1)?;
    connect(&mut s, 2, SECOND, 2)?;
    s.expire_wifi(Instant::now())?;
    Ok(s)
}

#[test]
fn audio_split_monitors_every_controller_without_learning_a_shared_profile() -> io::Result<()> {
    use passive::SplitOutcome;
    let now = Instant::now();
    let mut radio = Wifi::new(AP, vec![44], Recording::default());
    let mut s = audio_session(&mut radio, now)?;
    s.r.shared = true;
    s.r.io.policy = RadioPolicy::CARD;
    s.r.io.policy.split_stereo = true;
    s.passive = Some(Default::default());
    let station = nm::StationWatch::new(nm::Handoff::AudioTrial).with_station(Some(149));
    let guard = interface::Guard::new(Some(Arc::new(station)));
    s.confirm_channel(&guard);
    let mut watch = audio_channels::SplitWatch::new(now, None);
    for i in 0..=70 {
        let at = now + Duration::from_secs(i);
        for peer in s.r.peers.values_mut() {
            peer.last_seen = at;
        }
        s.r.peers[&2].audio.set(status::AudioDelivery {
            submitted: i * 125,
            stereo_acked: i * 125,
            ..Default::default()
        });
        watch.check(&s, at)?;
    }
    assert_eq!(watch.outcome(&Ok(())), Some(SplitOutcome::Clean));
    assert!(s.r.split && !s.can_recover_replies());
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
    assert!(guard.timings.lock().unwrap().is_none());
    assert!(guard.audio.lock().unwrap().is_none());
    let later = now + Duration::from_secs(71);
    s.r.peers.get_mut(&1).unwrap().last_seen = later;
    watch.check(&s, later)?;
    // A late wake or even a real timeout on pad 2 cannot evict pad 1.
    watch.check(&s, later + Duration::from_millis(500))?;
    let timeout = later + Duration::from_secs(1);
    s.expire_wifi(timeout)?;
    watch.check(&s, timeout)?;
    assert!(s.clients.0[&1].input_ready() && !s.clients.0.contains_key(&2));
    assert_eq!(watch.outcome(&Ok(())), Some(SplitOutcome::Clean));
    s.link_lost(1, "last player disconnected")?;
    let grace = timeout + crate::session::gamepads::GRACE;
    // link_lost normally uses Instant::now(). Match the simulated clock.
    for p in &mut s.reconnects.0 {
        p.pad.as_mut().unwrap().until = grace;
    }
    watch.check(&s, grace - Duration::from_millis(1))?;
    let off = watch.check(&s, grace);
    assert!(off.as_ref().is_err_and(is_shared_fallback));
    assert_eq!(watch.outcome(&off), Some(SplitOutcome::Clean));
    assert!(s.r.io.changes.borrow().is_empty());
    Ok(())
}

#[test]
fn audio_split_waits_for_a_full_idle_minute_on_every_pad() -> io::Result<()> {
    let start = Instant::now();
    let mut radio = Wifi::new(AP, vec![40], Recording::default());
    let mut s = audio_session(&mut radio, start)?;
    let shared = audio_channels::Score {
        loss: 43,
        feedback: true,
    };
    let mut watch =
        audio_channels::SplitWatch::new(start, Some((shared, Duration::from_secs(3600))));
    let mut check = |s: &mut Session<Wifi<Recording>>, seconds| {
        let at = start + Duration::from_secs(seconds);
        for peer in s.r.peers.values_mut() {
            peer.last_seen = at;
        }
        watch.check(s, at)
    };
    // Ongoing playback exceeds the margin for much longer than one minute.
    // Even a quiet controller must not lose the audio it is playing.
    for i in 1..=20 {
        s.r.peers[&1].audio.set(status::AudioDelivery {
            submitted: i * 558,
            expired: i * 67,
            stereo_acked: i * 558,
            ..Default::default()
        });
        check(&mut s, i * 5)?;
    }
    check(&mut s, 159)?;
    // A held button on the *other* controller may generate no repeats.
    let report = |sequence, pressed| {
        let mut data = [0; 14];
        data[0] = if pressed { 16 } else { 0 };
        gip::packet(0x20, 0, sequence, &data)
    };
    s.wifi_packet(
        &mut encrypted(SECOND, 2, 3, &report(2, true)),
        Instant::now(),
    )?;
    check(&mut s, 160)?;
    check(&mut s, 240)?;
    s.wifi_packet(
        &mut encrypted(SECOND, 2, 4, &report(3, false)),
        Instant::now(),
    )?;
    check(&mut s, 241)?;
    check(&mut s, 300)?;
    // A restarted headset must reset the timer before the next
    // five-second sample, even if it has not sent any packets yet.
    super::stereo::attach_stereo(&mut s, start + Duration::from_secs(301))?;
    check(&mut s, 301)?;
    check(&mut s, 370)?;
    s.clients.0.get_mut(&1).unwrap().endpoints.remove(&1);
    check(&mut s, 371)?;
    check(&mut s, 430)?;
    assert!(
        s.clients
            .0
            .values()
            .all(crate::session::Client::input_ready)
    );
    assert!(s.r.io.changes.borrow().is_empty());
    assert!(check(&mut s, 431).as_ref().is_err_and(is_shared_fallback));
    Ok(())
}

// Five-second deltas from continuous Series X|S playback. Submitted,
// dropped locally, reported failure, matched success. No audio payloads.
fn play_windows(
    s: &mut Session<Wifi<Recording>>,
    guard: &interface::Guard,
    at: Instant,
    frames: &[(u64, u64, u64, u64)],
) -> io::Result<Instant> {
    s.confirm_channel(guard);
    s.audio_maintenance(guard, at)?;
    let mut t = at;
    for &(sent, dropped, failed, acked) in frames {
        s.r.peers[&1].audio.update(|mut a| {
            a.submitted += sent;
            a.superseded += dropped;
            a.stereo_unacked += failed;
            a.stereo_acked += acked;
            a
        });
        t += Duration::from_secs(5);
        s.audio_maintenance(guard, t)?;
        s.confirm_channel(guard);
    }
    assert_eq!(s.r.io.playback_attempts.borrow().len(), 0);
    Ok(t)
}

#[test]
fn audio_channels_wait_for_every_pad_and_verify_the_candidate_on_normal_playback() -> io::Result<()>
{
    let now = Instant::now();
    let mut radio = Wifi::new(AP, vec![149, 1, 36, 161], Recording::default());
    let mut s = audio_session(&mut radio, now)?;
    let guard = interface::Guard::default();
    let saved = || guard.confirmed_channel.load(Ordering::Relaxed);
    let end = play_windows(
        &mut s,
        &guard,
        now,
        &[
            (625, 13, 5, 616),
            (645, 13, 4, 634),
            (630, 18, 0, 626),
            (630, 17, 1, 619),
            (618, 19, 1, 601),
            (630, 19, 0, 584),
            (645, 1, 1, 636),
            (653, 0, 3, 651),
            (652, 4, 0, 651),
            (647, 2, 2, 640),
            (642, 13, 3, 636),
            (632, 8, 2, 623),
        ],
    )?;
    let later = |secs| end + Duration::from_secs(secs);
    assert_eq!(saved(), 149);
    s.remove(1, "headset off")?;
    s.audio_maintenance(&guard, later(1))?;
    s.audio_maintenance(&guard, later(90))?;
    assert!(s.r.io.changes.borrow().is_empty());
    s.remove(2, "second pad off")?;
    s.audio_maintenance(&guard, later(91))?;
    assert!(guard.check_nearby.load(Ordering::Relaxed));
    guard.nearby.lock().unwrap().costs[0] = 12; // recent APs on channel 36
    s.audio_maintenance(&guard, later(120))?;
    assert!(s.r.io.changes.borrow().is_empty());
    s.audio_maintenance(&guard, later(121))?;
    assert_eq!(*s.r.io.changes.borrow(), [(161, false)]);
    assert_eq!(s.r.scan, [149, 1, 36, 161]);
    assert_eq!(s.r.channel(), 161);
    assert_eq!(s.r.alternatives().next(), Some(149));
    assert!(s.pair.reconnecting && !s.pair.accepts(Instant::now()));
    assert_eq!(
        s.snapshot(later(122))
            .channel_optimization
            .unwrap()
            .last_change
            .unwrap()
            .reason,
        status::ChannelReason::AudioDelivery
    );
    connect(&mut s, 1, FIRST, 3)?;
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&guard);
    assert_eq!(saved(), 149); // gamepad input cannot prove audio quality
    let done = play_windows(
        &mut s,
        &guard,
        later(123),
        &[
            (638, 0, 2, 633),
            (637, 6, 2, 635),
            (646, 4, 0, 638),
            (638, 0, 1, 634),
            (645, 0, 0, 645),
            (604, 21, 1, 596),
            (646, 5, 2, 644),
            (637, 0, 0, 637),
            (626, 0, 0, 625),
            (643, 0, 2, 640),
            (644, 0, 1, 642),
            (642, 0, 2, 628),
        ],
    )?;
    assert_eq!(saved(), 161);
    s.remove(1, "done")?;
    s.audio_maintenance(&guard, done)?;
    s.audio_maintenance(&guard, done + Duration::from_secs(90))?;
    assert_eq!(*s.r.io.changes.borrow(), [(161, false)]);
    Ok(())
}

#[test]
fn audio_channels_ignore_short_spikes_and_missing_feedback_and_yield_to_network_changes()
-> io::Result<()> {
    for case in [
        "one burst",
        "no reports",
        "handoff",
        "read only",
        "pairing",
        "clean finish",
    ] {
        let now = Instant::now();
        let mut radio = Wifi::new(AP, vec![36, 44], Recording::default());
        let mut s = audio_session(&mut radio, now)?;
        let guard = interface::Guard::default();
        let mut frames = [(615, 10, 0, 615); 12];
        match case {
            "one burst" => {
                frames.fill((625, 0, 0, 625));
                frames[5] = (525, 100, 0, 525);
            }
            "no reports" => frames.fill((625, 0, 0, 0)),
            "read only" => s.read_only = true,
            _ => {}
        }
        let mut end = play_windows(&mut s, &guard, now, &frames)?;
        if case == "clean finish" {
            end = play_windows(&mut s, &guard, end, &[(625, 0, 0, 625); 12])?;
        }
        s.remove(1, "off")?;
        s.remove(2, "off")?;
        s.audio_maintenance(&guard, end)?;
        if case == "handoff" {
            guard.transition(interface::Transition::Shared);
            s.confirm_channel(&guard);
            guard.transition(interface::Transition::Independent(vec![36, 44]));
            s.confirm_channel(&guard);
        }
        if case == "pairing" {
            s.start_pairing(Instant::now())?;
        }
        s.audio_maintenance(&guard, end + Duration::from_secs(35))?;
        assert!(s.r.io.changes.borrow().is_empty(), "{case}");
    }
    Ok(())
}

#[test]
fn audio_channels_defer_for_a_probe_and_recover_a_refused_candidate_without_tx_status()
-> io::Result<()> {
    let now = Instant::now();
    let mut radio = Wifi::new(AP, vec![6, 11, 1], Recording::default());
    let mut s = audio_session(&mut radio, now)?;
    let guard = interface::Guard::default();
    let end = play_windows(&mut s, &guard, now, &[(615, 10, 0, 0); 12])?;
    s.remove(1, "off")?;
    s.remove(2, "off")?;
    s.audio_maintenance(&guard, end)?;
    s.wifi_packet(&mut packet(FIRST, 0x40, &[]), end + Duration::from_secs(29))?;
    s.audio_maintenance(&guard, end + Duration::from_secs(30))?;
    assert!(s.r.io.changes.borrow().is_empty());
    s.r.io.tune_error.set(Some(nix::libc::EINVAL));
    s.audio_maintenance(&guard, end + Duration::from_secs(61))?;
    assert_eq!(*s.r.io.changes.borrow(), [(11, false), (6, false)]);
    assert_eq!(s.r.scan, [6, 1]);
    assert_eq!(s.r.channel(), 6);
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 6);
    assert!(
        s.snapshot(now)
            .channel_optimization
            .unwrap()
            .last_change
            .is_none()
    );
    s.audio_maintenance(&guard, end + Duration::from_secs(150))?;
    assert_eq!(s.r.io.changes.borrow().len(), 2);
    Ok(())
}

#[test]
fn audio_channels_only_rate_the_connected_station_and_ignore_a_split_radio() -> io::Result<()> {
    for split in [true, false] {
        let now = Instant::now();
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = audio_session(&mut radio, now)?;
        s.r.shared = true;
        s.r.audio_channels = Some(Box::new(audio_channels::Learning::new(Mode::Share)));
        s.optimizer = None;
        s.passive = Some(Default::default());
        let guard = interface::Guard::default();
        // With no actual station watcher, confirm_channel recomputes split as false.
        for i in 0..=12 {
            s.r.split = split;
            s.r.peers[&1].audio.set(status::AudioDelivery {
                submitted: i * 625,
                stereo_unacked: i * 10,
                stereo_acked: i * 615,
                ..Default::default()
            });
            s.audio_maintenance(&guard, now + Duration::from_secs(5 * i))?;
        }
        s.confirm_channel(&guard);
        assert_eq!(
            guard.passive_quality(),
            (!split).then_some(status::ChannelQuality::Degraded)
        );
        assert_eq!(
            guard.shared_audio.lock().unwrap().as_ref().map(|v| v.0),
            (!split).then_some(36)
        );
        guard.transition(interface::Transition::Independent(vec![36]));
        assert!(guard.shared_audio.lock().unwrap().is_none());
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 0);
        assert!(guard.audio.lock().unwrap().is_none());
        assert!(s.r.io.changes.borrow().is_empty());
    }
    Ok(())
}

// Replay recorded three-player counters with the headset disconnecting
// first. An idle stick or a departing headset must never move other pads.
#[test]
fn audio_channels_keep_three_players_on_their_channel_until_the_last_one_leaves() -> io::Result<()>
{
    const THIRD: Mac = [0x7e, 7, 8, 9, 10, 11];
    let mut radio = Wifi::new(AP, vec![149, 161], Recording::default());
    radio.audio_channels = Some(Box::new(audio_channels::Learning::new(Mode::Dedicated(
        None,
    ))));
    let now = Instant::now();
    let mut s = Session::new(
        &mut radio,
        false,
        now,
        Bonds::fixture([FIRST, SECOND, THIRD]),
    );
    let guard = interface::Guard::default();
    let join = |s: &mut Session<Wifi<Recording>>| -> io::Result<()> {
        for (id, mac) in [(1, FIRST), (2, SECOND), (3, THIRD)] {
            connect(s, id, mac, id)?;
        }
        s.expire_wifi(Instant::now())?;
        Ok(())
    };
    join(&mut s)?;
    let end = play_windows(
        &mut s,
        &guard,
        now,
        &[
            (536, 91, 0, 534),
            (553, 84, 0, 553),
            (577, 61, 0, 574),
            (560, 69, 0, 550),
            (602, 47, 0, 599),
            (556, 69, 1, 555),
            (581, 59, 1, 578),
            (562, 61, 0, 558),
            (624, 19, 1, 622),
            (615, 19, 6, 607),
            (603, 32, 3, 596),
            (611, 28, 1, 606),
        ],
    )?;
    let later = |secs| end + Duration::from_secs(secs);
    for slot in 1..=3 {
        s.remove(slot, "off")?;
        s.audio_maintenance(&guard, later(60 * u64::from(slot)))?;
        assert!(s.r.io.changes.borrow().is_empty());
    }
    s.audio_maintenance(&guard, later(211))?;
    assert_eq!(s.r.channel(), 161);
    join(&mut s)?;
    let done = play_windows(
        &mut s,
        &guard,
        later(215),
        &[
            (626, 0, 0, 626),
            (637, 0, 0, 636),
            (638, 0, 2, 634),
            (623, 0, 2, 622),
            (638, 0, 2, 636),
            (640, 0, 0, 638),
            (624, 0, 0, 624),
            (641, 0, 0, 641),
            (635, 0, 0, 635),
            (640, 0, 0, 640),
            (628, 0, 0, 627),
            (640, 0, 0, 641),
        ],
    )?;
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 161);
    assert_eq!(*s.r.io.changes.borrow(), [(161, false)]);
    assert_eq!(s.snapshot(done).connected, 3);
    Ok(())
}

fn generic_audio_radio() -> Wifi<Recording> {
    let caps = TxCapabilities::default();
    let policy = hardware::Device::default().card_policy(caps);
    assert_eq!(policy, RadioPolicy::CARD);
    let mut r = Wifi::new(
        AP,
        vec![36, 44],
        Recording {
            policy,
            ..Default::default()
        },
    );
    r.adaptive = Some(adaptive::Adaptive::for_card(
        Mode::Independent,
        policy,
        caps,
        false,
        false,
        [],
    ));
    r
}

fn empty_audio_trial(
    s: &mut Session<Wifi<Recording>>,
    g: &interface::Guard,
    now: Instant,
) -> io::Result<()> {
    let end = play_windows(s, g, now, &[(615, 10, 0, 0); 12])?;
    s.remove(1, "headset switched off")?;
    s.remove(2, "input pad switched off")?;
    s.audio_maintenance(g, end)?;
    s.audio_maintenance(g, end + Duration::from_secs(31))?;
    assert!(s.pair.reconnecting);
    assert_eq!(s.r.channel(), 44);
    assert_eq!(g.confirmed_channel.load(Ordering::Relaxed), 36);
    // No response on the trial channel. Take the next regular empty dwell.
    s.pair.next_scan = Some(Instant::now());
    s.tick()?;
    assert_eq!(s.r.channel(), 36);
    Ok(())
}

#[test]
fn audio_channels_reconnect_timeout_returns_to_proven_channel() -> io::Result<()> {
    let now = Instant::now();
    let mut radio = generic_audio_radio();
    let mut s = audio_session(&mut radio, now)?;
    let g = interface::Guard::default();
    empty_audio_trial(&mut s, &g, now)?;
    s.pair.until = Instant::now();
    s.tick()?;
    assert!(!s.pair.reconnecting && s.pair.next_scan.is_none());
    assert_eq!(
        s.r.channel(),
        36,
        "candidate without any input got the indefinite dwell"
    );
    Ok(())
}

#[test]
fn audio_channels_old_channel_reconnect_keeps_pairing_preference() -> io::Result<()> {
    let now = Instant::now();
    let mut radio = generic_audio_radio();
    let mut s = audio_session(&mut radio, now)?;
    let g = interface::Guard::default();
    empty_audio_trial(&mut s, &g, now)?;
    connect(&mut s, 1, FIRST, 3)?;
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&g);
    assert_eq!(s.r.channel(), 36);
    assert_eq!(g.confirmed_channel.load(Ordering::Relaxed), 36);
    s.remove(1, "off")?;
    s.start_pairing(Instant::now())?;
    assert_eq!(
        s.r.channel(),
        36,
        "opened pairing on unverified trial after reconnecting on original"
    );
    Ok(())
}

#[test]
fn audio_channels_startup_trial_keeps_the_saved_channel_first_for_restoration() {
    let mut learning = audio_channels::Learning::new(Mode::Independent);
    let mut scan = vec![36, 1, 44, 161];
    learning.try_first(audio_channels::Trial::new(44), &mut scan);
    assert_eq!(scan[0], 44);
    let mut r = Wifi::new(AP, scan, Recording::default());
    r.audio_channels = Some(Box::new(learning));
    let first = r.begin_audio_trial();
    assert_eq!(first, ReconnectChannel::AudioTrial);
    let started = Instant::now();
    let mut session = Session::new(&mut r, false, started, Bonds::fixture([FIRST]));
    session.pair.reconnect_scan(started, first);
    assert_eq!(
        session.pair.next_scan,
        Some(started + Duration::from_secs(15))
    );
    assert_eq!(session.pair.until, started + Duration::from_secs(60));
    assert!(!session.pair.accepts(started));
    assert_eq!(r.channel(), 44);
    assert_eq!(r.alternatives().next(), Some(36));
    r.restore_preferred_channel().unwrap();
    assert_eq!(r.channel(), 36);
}

#[test]
fn audio_channels_reinspected_role_keeps_its_own_fallback_and_scan_order() {
    for actual in [vec![149, 1, 40, 36], vec![36, 1, 44], vec![36], vec![40, 1]] {
        let mut learning = audio_channels::Learning::new(Mode::Independent);
        let mut plan = [149, 36, 40, 44];
        learning.try_first(audio_channels::Trial::new(36), &mut plan);
        let mut r = Wifi::new(AP, actual.clone(), Recording::default());
        r.audio_channels = Some(Box::new(learning));
        assert_eq!(r.begin_audio_trial(), ReconnectChannel::Candidate);
        assert_eq!(r.scan, actual);
        assert_eq!(r.channel(), actual[0]);
        assert!(!r.audio_channels.as_ref().unwrap().testing(36));
    }
}

fn busy_149() -> interface::Nearby {
    let mut row = netlink::Attributes::default();
    row.number(2, 5745);
    row.number(7, -5800i32 as u32);
    row.number(10, 64);
    row.put(6, &[192, 5, 1, 155, 0, 255, 255]);
    let mut dump = netlink::Attributes::default();
    dump.put(47 | 0x8000, row.bytes());
    interface::nearby_channels(dump.bytes())
}

#[test]
fn audio_channels_idle_refresh_avoids_the_saved_block_and_bounds_fallback_time() -> io::Result<()> {
    for refused in [false, true] {
        let mut radio = generic_audio_radio();
        let original = [161, 149, 1, 153, 36, 40, 44, 48, 157];
        radio.scan = original.to_vec();
        let guard = interface::Guard::default();
        let begin = Instant::now();
        let mut s = audio_session(&mut radio, begin)?;
        let bad = play_windows(&mut s, &guard, begin, &[(595, 30, 0, 0); 12])?;
        // A driver without transmit reports needs two clean minutes.
        let end = play_windows(&mut s, &guard, bad, &[(625, 0, 0, 0); 24])?;
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 161);
        s.remove(1, "headset off")?;
        s.audio_maintenance(&guard, end + Duration::from_secs(35))?;
        assert!(s.r.io.changes.borrow().is_empty());
        s.remove(2, "second pad off")?;
        let at = |t: u64| end + Duration::from_secs(36 + t);
        s.audio_maintenance(&guard, at(0))?;
        assert!(guard.check_nearby.swap(false, Ordering::Relaxed));
        s.audio_maintenance(&guard, at(24))?;
        assert!(!guard.check_nearby.load(Ordering::Relaxed));
        s.audio_maintenance(&guard, at(25))?;
        assert!(guard.check_nearby.swap(false, Ordering::Relaxed));
        *guard.nearby.lock().unwrap() = busy_149();
        s.audio_maintenance(&guard, at(29))?;
        assert!(!guard.check_nearby.load(Ordering::Relaxed));
        assert!(s.r.io.changes.borrow().is_empty());
        if refused {
            s.r.io.tune_error.set(Some(nix::libc::EINVAL));
        }
        s.audio_maintenance(&guard, at(30))?;
        if refused {
            assert_eq!(*s.r.io.changes.borrow(), [(36, false), (161, false)]);
            assert!(!s.r.scan.contains(&36));
            assert!(!s.pair.reconnecting);
        } else {
            let start = s.pair.until - Duration::from_secs(60);
            assert_eq!(s.r.channel(), 36);
            for (elapsed, channel) in [(2, 40), (3, 44), (4, 48), (5, 161)] {
                let due = start + Duration::from_secs(elapsed);
                assert_eq!(s.pair.next_scan, Some(due));
                assert_eq!(s.pair.tick(due, &s.clients), crate::session::Tick::Scan);
                s.r.next_channel(false)?;
                assert_eq!(s.r.channel(), channel);
                s.pair.scan_complete(due);
            }
            s.start_pairing(Instant::now())?;
            assert_eq!(s.r.scan, original);
        }
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 161);
        assert_eq!(s.r.channel(), 161);
    }
    Ok(())
}

#[test]
fn audio_channels_avoid_a_busy_80_mhz_block_and_wait_for_a_late_pad() -> io::Result<()> {
    let guard = interface::Guard::default();
    let mut radio = generic_audio_radio();
    // Without width information the first unmeasured channel would be 161.
    radio.scan = vec![149, 161, 153, 157, 1, 36];
    let mut s = audio_session(&mut radio, Instant::now())?;
    let end = play_windows(&mut s, &guard, Instant::now(), &[(560, 65, 0, 0); 12])?;
    assert!(s.r.io.changes.borrow().is_empty());
    s.remove(1, "headset off")?;
    s.remove(2, "pad off")?;
    s.audio_maintenance(&guard, end)?;
    *guard.nearby.lock().unwrap() = busy_149();
    s.audio_maintenance(&guard, end + Duration::from_secs(30))?;
    assert_eq!(*s.r.io.changes.borrow(), [(36, false)]);
    assert_eq!(s.r.alternatives().next(), Some(149));
    let started = s.pair.until - Duration::from_secs(60);
    assert_eq!(s.pair.next_scan, Some(started + Duration::from_secs(15)));
    // The controller associated 13.3 s after startup in the field.
    assert!(matches!(
        s.pair
            .tick(started + Duration::from_millis(13_300), &s.clients),
        crate::session::Tick::Idle
    ));
    connect(&mut s, 1, FIRST, 3)?;
    let now = Instant::now();
    s.expire_wifi(now)?;
    s.confirm_channel(&guard);
    assert_eq!(s.r.channel(), 36);
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 149);
    // A generic card without reports needs two clean minutes before saving.
    play_windows(&mut s, &guard, now, &[(625, 0, 0, 0); 24])?;
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 36);
    assert_eq!(*s.r.io.changes.borrow(), [(36, false)]);
    Ok(())
}

const GENERIC_SCAN: [u8; 11] = [149, 36, 1, 40, 6, 44, 11, 48, 153, 157, 161];

fn rotate_from_149<'a>(
    radio: &'a mut Wifi<Recording>,
    guard: &interface::Guard,
) -> io::Result<Session<'a, Wifi<Recording>>> {
    radio.scan = GENERIC_SCAN.to_vec();
    let mut s = audio_session(radio, Instant::now())?;
    let end = play_windows(&mut s, guard, Instant::now(), &[(590, 35, 0, 0); 12])?;
    s.remove(1, "off")?;
    s.remove(2, "off")?;
    s.audio_maintenance(guard, end)?;
    *guard.nearby.lock().unwrap() = busy_149();
    s.audio_maintenance(guard, end + Duration::from_secs(31))?;
    assert_eq!(s.r.channel(), 36);
    assert_eq!(
        s.r.alternatives().take(4).collect::<Vec<_>>(),
        [40, 44, 48, 149]
    );
    Ok(s)
}

// Replay the 15.77 s association on a card with no TX status. Do not
// mistake a successful input connection for verified audio delivery.
#[test]
fn audio_channels_late_association_gets_another_clear_channel_before_149() -> io::Result<()> {
    let mut radio = generic_audio_radio();
    let guard = interface::Guard::default();
    let mut s = rotate_from_149(&mut radio, &guard)?;
    guard.audio.lock().unwrap().take();
    s.pair.next_scan = Some(Instant::now());
    s.tick()?;
    assert_eq!(s.r.channel(), 40);
    let now = Instant::now();
    s.audio_maintenance(&guard, now)?;
    let pending = guard.audio.lock().unwrap().take().unwrap();
    let saved = serde_json::to_value(pending).unwrap();
    assert_eq!(saved[0]["last_trial"], 36);
    assert_eq!(saved[0]["score"]["loss"], 560);
    assert!(matches!(
        s.pair.tick(now + Duration::from_millis(770), &s.clients),
        crate::session::Tick::Idle
    ));
    connect(&mut s, 1, FIRST, 3)?;
    s.expire_wifi(Instant::now())?;
    s.confirm_channel(&guard);
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 149);
    assert!(s.pair.next_scan.is_none());
    play_windows(&mut s, &guard, now, &[(625, 0, 0, 0); 24])?;
    assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 40);
    assert_eq!(*s.r.io.changes.borrow(), [(36, false), (40, false)]);
    Ok(())
}

#[test]
fn audio_channels_generic_rotation_wraps_once_and_respects_timeout_and_pairing() -> io::Result<()> {
    for manual in [false, true] {
        let mut radio = generic_audio_radio();
        let guard = interface::Guard::default();
        let mut s = rotate_from_149(&mut radio, &guard)?;
        let deadline = s.pair.until;
        for ch in [40, 44, 48, 149] {
            s.pair.next_scan = Some(Instant::now());
            s.tick()?;
            assert_eq!(s.r.channel(), ch);
            assert_eq!(s.pair.until, deadline);
            assert!(!s.pair.accepts(Instant::now()));
            assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 149);
            if manual {
                s.start_pairing(Instant::now())?;
                assert!(s.pair.accepts(Instant::now()));
                break;
            }
        }
        if !manual {
            s.pair.until = Instant::now();
            s.tick()?;
            assert!(s.pair.next_scan.is_none());
        }
        assert_eq!(s.r.channel(), 149);
        assert_eq!(s.r.scan, GENERIC_SCAN);
        assert!(!s.r.audio_channels.as_ref().unwrap().testing(40));
    }
    Ok(())
}

fn retry_from_149<'a>(
    radio: &'a mut Wifi<Recording>,
    guard: &interface::Guard,
) -> io::Result<(Session<'a, Wifi<Recording>>, Instant)> {
    let mut s = rotate_from_149(radio, guard)?;
    let start = s.pair.until - Duration::from_secs(60);
    assert_eq!(s.pair.next_scan, Some(start + Duration::from_secs(15)));
    // Leave the first channel unanswered, then recover on the old
    // preference. A second trial still needs fresh playback evidence.
    s.pair.next_scan = Some(Instant::now());
    s.tick()?;
    s.pair.until = Instant::now();
    s.tick()?;
    assert_eq!(s.r.channel(), 149);
    connect(&mut s, 1, FIRST, 3)?;
    s.expire_wifi(Instant::now())?;
    let end = play_windows(
        &mut s,
        guard,
        start + Duration::from_secs(62),
        &[(590, 35, 0, 0); 12],
    )?;
    s.remove(1, "off")?;
    s.audio_maintenance(guard, end)?;
    s.audio_maintenance(guard, end + Duration::from_secs(31))?;
    assert_eq!(s.r.channel(), 40);
    assert_eq!(
        s.r.alternatives().take(4).collect::<Vec<_>>(),
        [44, 48, 36, 149]
    );
    Ok((s, end))
}

#[test]
fn audio_channels_retry_advances_the_same_fallbacks_without_skipping_any() -> io::Result<()> {
    for repeat in [false, true] {
        let mut radio = generic_audio_radio();
        let guard = interface::Guard::default();
        let mut s = if repeat {
            retry_from_149(&mut radio, &guard)?.0
        } else {
            rotate_from_149(&mut radio, &guard)?
        };
        let start = s.pair.until - Duration::from_secs(60);
        let mut at = start;
        // Count only listening time. Model a 200 ms AP restart on each hop.
        let restart = Duration::from_millis(200);
        let mut visited = vec![s.r.channel()];
        while visited.len() < GENERIC_SCAN.len() {
            let due = s.pair.next_scan.unwrap();
            assert_eq!(s.pair.tick(due, &s.clients), crate::session::Tick::Scan);
            s.r.next_channel(false)?;
            at = due + restart;
            s.pair.scan_complete(at);
            visited.push(s.r.channel());
        }
        assert_eq!(&visited[4..], [149, 1, 6, 11, 153, 157, 161]);
        visited.sort_unstable();
        let mut allowed = GENERIC_SCAN;
        allowed.sort_unstable();
        assert_eq!(visited, allowed);
        let listening = at - start - restart * 10;
        assert_eq!(listening, Duration::from_secs(if repeat { 14 } else { 24 }));
        assert_eq!(s.pair.until, start + Duration::from_secs(60));
    }
    Ok(())
}

#[test]
fn audio_channels_retry_shortens_only_silent_discovery_on_a_generic_card() -> io::Result<()> {
    for probe in [false, true] {
        let mut radio = generic_audio_radio();
        let guard = interface::Guard::default();
        let (mut s, end) = retry_from_149(&mut radio, &guard)?;
        let start = s.pair.until - Duration::from_secs(60);
        let at = |ms| start + Duration::from_millis(ms);
        assert!(!s.pair.accepts(start));
        assert_eq!(
            s.pair.tick(at(4999), &s.clients),
            crate::session::Tick::Idle
        );
        if probe {
            s.wifi_packet(&mut packet(FIRST, 0x40, &[]), at(4900))?;
            assert_eq!(s.pair.next_scan, Some(at(15000)));
            assert_eq!(
                s.pair.tick(at(13300), &s.clients),
                crate::session::Tick::Idle
            );
            s.wifi_packet(&mut packet(FIRST, 0x40, &[]), at(14800))?;
            assert_eq!(s.pair.next_scan, Some(at(16800)));
        } else {
            s.wifi_packet(&mut packet([9; 6], 0x40, &[]), at(4900))?;
            assert_eq!(
                s.pair.tick(at(5000), &s.clients),
                crate::session::Tick::Scan
            );
            s.r.next_channel(false)?;
            assert_eq!(s.r.channel(), 44);
            // Driver time is outside the listening interval.
            s.pair.scan_complete(at(6800));
            assert_eq!(s.pair.next_scan, Some(at(7800)));
            s.wifi_packet(&mut packet(FIRST, 0x40, &[]), at(7700))?;
            assert_eq!(s.pair.next_scan, Some(at(9700)));
        }
        assert_eq!(s.pair.until, at(60000));
        connect(&mut s, 1, FIRST, 4)?;
        s.expire_wifi(Instant::now())?;
        s.confirm_channel(&guard);
        assert!(s.pair.next_scan.is_none());
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 149);
        play_windows(
            &mut s,
            &guard,
            end + Duration::from_secs(60),
            &[(625, 0, 0, 0); 24],
        )?;
        assert_eq!(
            guard.confirmed_channel.load(Ordering::Relaxed),
            if probe { 40 } else { 44 }
        );
    }
    Ok(())
}

#[test]
fn audio_channels_secondary_driver_refusal_returns_to_saved_channel_and_prunes() -> io::Result<()> {
    for errno in [nix::libc::EINVAL, nix::libc::EOPNOTSUPP] {
        let mut radio = generic_audio_radio();
        let guard = interface::Guard::default();
        let mut s = rotate_from_149(&mut radio, &guard)?;
        s.r.io.tune_error.set(Some(errno));
        s.pair.next_scan = Some(Instant::now());
        s.tick()?;
        assert_eq!(
            *s.r.io.changes.borrow(),
            [(36, false), (40, false), (149, false)]
        );
        assert_eq!(s.r.channel(), 149);
        assert_eq!(
            s.r.scan,
            GENERIC_SCAN
                .into_iter()
                .filter(|&ch| ch != 40)
                .collect::<Vec<_>>()
        );
        assert_eq!(guard.confirmed_channel.load(Ordering::Relaxed), 149);
        assert!(!s.r.audio_channels.as_ref().unwrap().testing(44));
    }
    Ok(())
}
