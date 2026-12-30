// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;
pub(super) use fixture::add_channel;

#[test]
fn voice_queue_changes_only_the_xbox_interfaces_voice_category() {
    for (balanced, txop, min, max, aifs) in [(true, 0u16, 7u16, 15u16, 3u8), (false, 47, 3, 7, 2)] {
        let request = voice_queue(73, balanced);
        let data = request.bytes();
        assert_eq!(attributes(data).count(), 2);
        assert_eq!(number(data, IFINDEX), Some(73));
        let queues = get(data, 37).unwrap();
        assert_eq!(attributes(queues).count(), 1);
        let voice = get(queues, 1).unwrap();
        assert_eq!(attributes(voice).count(), 5);
        assert_eq!(get(voice, 1), Some([0].as_slice()));
        assert_eq!(get(voice, 2), Some(txop.to_ne_bytes().as_slice()));
        assert_eq!(get(voice, 3), Some(min.to_ne_bytes().as_slice()));
        assert_eq!(get(voice, 4), Some(max.to_ne_bytes().as_slice()));
        assert_eq!(get(voice, 5), Some([aifs].as_slice()));
    }
}

#[test]
fn scan_timing_retries_each_transition_once_and_handles_cancellation() {
    let mut timing = ScanTiming::default();
    let mut attempts = Vec::new();
    for active in [false, true, true, true, false, false, false, true, false] {
        timing.update(active, false, |requested| {
            attempts.push(requested);
            Err(io::ErrorKind::TimedOut.into())
        });
    }
    assert_eq!(attempts, [true, true, false, false, true, false]);
    timing.update(false, false, |_| Ok(()));
    timing.update(false, true, |_| panic!("restoration already succeeded"));
}

#[test]
fn sustained_shared_lag_allows_one_scan_policy_recheck_per_play_session() {
    let mut timing = ScanTiming::default();
    for _ in 0..2 {
        let mut requests = Vec::new();
        for (active, degraded) in [
            (true, false),
            (true, false),
            (true, true),
            (true, true),
            (true, false),
            (true, true),
            (false, true),
            (false, true),
        ] {
            timing.update(active, degraded, |requested| {
                requests.push(requested);
                Ok(())
            });
        }
        assert_eq!(requests, [true, true, false]);
    }
}

#[test]
#[ignore = "requires the private NetworkManager bus and station in tests/wifi-toggle.sh"]
fn live_ap_yields_to_activation() -> io::Result<()> {
    assert_eq!(std::env::var("XAX_TEST_PRIVATE_NM").as_deref(), Ok("1"));
    let station = Path::new("/sys/class/net/wl-card");
    let radio = || Channels {
        preference: roam::Preference::default(),
        parent: 23,
        phy: 5,
        station: Station::shared(
            "wl-card".into(),
            Some(25),
            nm::StationWatch::new(nm::Handoff::SameChannel),
        ),
        ap: 24,
        ap_role: P2P_GO,
        mac: [2; 6],
        channel: Arc::new(Mutex::new(161)),
    };
    fs::write("/tmp/nm-state", "30")?;
    assert!(radio().keep_ap(|_| unreachable!()).is_err());
    fs::write("/tmp/startup", "started")?;
    fs::write(station.join("carrier"), "1")?;
    assert!(radio().keep_ap(|_| unreachable!()).is_err());
    fs::write(station.join("carrier"), "0")?;
    // The AP must still exist and its current channel must remain legal.
    assert!(radio().keep_ap(|_| Err(invalid())).is_err());
    assert!(radio().keep_ap(|_| Ok(vec![36, 1])).is_err());
    let channels = radio();
    let guard = Guard::new(channels.station.watch().cloned());
    assert!(channels.station.sharing());
    assert!(channels.station.can_tune().is_err());
    let scan = channels.keep_ap(|monitor| {
        assert_eq!(monitor, 25);
        assert!(channels.station.can_tune().is_ok());
        Ok(vec![36, 1, 161])
    })?;
    assert_eq!(scan, [161, 36, 1]);
    assert!(!guard.ended());
    fs::write("/tmp/activate", "")?;
    let limit = Instant::now() + Duration::from_secs(2);
    while !guard.ended() && Instant::now() < limit {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(guard.ended());
    assert!(
        channels
            .check_watch()
            .as_ref()
            .is_err_and(super::super::is_station_change)
    );
    assert_eq!(link(station)?, Link::Disconnected);
    assert!(radio().keep_ap(|_| unreachable!()).is_err());
    Ok(())
}

#[test]
fn controller_queue_enables_uapsd_with_the_controlled_port_closed() {
    let peer = [2, 1, 2, 3, 4, 5];
    let add = station_attrs(73, peer, Some(2), ControllerDelivery::DriverUapsd);
    let flags = get(add.bytes(), STA_FLAGS2).unwrap();
    assert_eq!(&flags[..4], &10u32.to_ne_bytes());
    assert_eq!(&flags[4..], &8u32.to_ne_bytes());
    let wme = get(add.bytes(), STA_WME).unwrap();
    assert_eq!(get(wme, 1), Some([15].as_slice()));
    assert_eq!(get(wme, 2), Some([1].as_slice()));
    assert_eq!(
        station_attrs(73, peer, None, ControllerDelivery::DriverUapsd).bytes(),
        station_attrs(73, peer, None, ControllerDelivery::HostManaged).bytes()
    );
}

#[test]
fn pairing_station_keeps_the_port_closed_and_deletes_only_one_peer() {
    let peer = [2, 1, 2, 3, 4, 5];
    for aid in [Some(1), Some(8), None] {
        let attrs = station_attrs(73, peer, aid, ControllerDelivery::HostManaged);
        let data = attrs.bytes();
        assert_eq!(number(data, IFINDEX), Some(73));
        assert_eq!(get(data, MAC), Some(peer.as_slice()));
        if let Some(id) = aid {
            assert_eq!(get(data, STA_AID), Some(id.to_ne_bytes().as_slice()));
            let flags = get(data, STA_FLAGS2).unwrap();
            assert_eq!(&flags[..4], &2u32.to_ne_bytes());
            assert_eq!(&flags[4..], &[0; 4]);
            assert_eq!(attributes(data).count(), 7);
        } else {
            assert_eq!(attributes(data).count(), 2);
        }
    }
}

#[test]
fn cache_health_needs_the_associated_peer_on_the_expected_frequency() {
    let mut results = Attributes::default();
    let mac = [2; 6];
    for (addr, mhz, status, age) in [
        (mac, 5805, 0, 1),
        ([4; 6], 5805, 1, 2),
        (mac, 6135, 1, 3),
        (mac, 5805, 1, 8412),
    ] {
        let mut row = Attributes::default();
        row.put(1, &addr);
        row.number(2, mhz);
        row.number(9, status);
        row.number(10, age);
        results.put(47 | 0x8000, row.bytes());
    }
    assert_eq!(last_seen_ms(results.bytes(), &mac, 5805, true), Some(8412));
    assert_eq!(last_seen_ms(results.bytes(), &mac, 5220, true), None);
    assert_eq!(last_seen_ms(results.bytes(), &mac, 5805, false), Some(1));
}

#[test]
fn roam_interval_comes_only_from_the_freshest_matching_bss() {
    let mac = [2; 6];
    let mut rows = Attributes::default();
    let add = |rows: &mut Attributes, addr: Mac, freq, age, intervals: &[u16]| {
        let mut row = Attributes::default();
        row.put(1, &addr);
        row.number(2, freq);
        row.number(10, age);
        for tu in intervals {
            row.put(4, &tu.to_ne_bytes());
        }
        rows.put(47, row.bytes());
    };
    let read = |rows: &Attributes| seen_recently(rows.bytes(), &mac, 5220);
    add(&mut rows, mac, 5220, 25_000, &[150]);
    add(&mut rows, mac, 5180, 1, &[160]);
    add(&mut rows, [4; 6], 5220, 1, &[170]);
    assert!(read(&rows).is_none());
    add(&mut rows, mac, 5220, 20, &[102]);
    add(&mut rows, mac, 5220, 25, &[100]);
    assert_eq!(read(&rows).unwrap().interval, Some(102));
    add(&mut rows, mac, 5220, 20, &[100]);
    assert_eq!(read(&rows).unwrap().interval, None);
    for (age, values) in [(17, &[0][..]), (13, &[]), (12, &[100, 100])] {
        add(&mut rows, mac, 5220, age, values);
        assert_eq!(read(&rows).unwrap().interval, None);
    }
}

#[test]
fn a_cached_name_is_insufficient_for_a_return_roam() {
    let mac = unicast_address("02:00:00:00:11:AB").unwrap();
    let mut results = Attributes::default();
    let add = |rows: &mut Attributes, addr: Mac, freq: u32, age: Option<u32>| {
        let mut bss = Attributes::default();
        bss.put(1, &addr);
        bss.number(2, freq);
        if let Some(ms) = age {
            bss.number(10, ms);
        }
        rows.put(47 | 0x8000, bss.bytes());
    };
    add(&mut results, mac, 6135, None);
    add(&mut results, mac, 6135, Some(25_000));
    add(&mut results, mac, 6135, Some(31_050));
    add(&mut results, [4; 6], 6135, Some(1));
    add(&mut results, mac, 5805, Some(5));
    assert!(seen_recently(results.bytes(), &mac, 6135).is_none());
    add(&mut results, mac, 6135, Some(24_999));
    assert!(seen_recently(results.bytes(), &mac, 6135).is_some());
}

#[test]
fn receivers_and_disconnected_cards_scan_only_permitted_channels() {
    let allowed = CHANNELS
        .into_iter()
        .filter(|c| [1, 11, 36, 44, 161].contains(c))
        .collect::<Vec<_>>();
    let receiver = Mode::Receiver {
        ifindex: 9,
        resume: None,
    };
    for mode in [receiver, Mode::Dedicated(None), Mode::Independent] {
        assert_eq!(check_channel(mode, None, &allowed).unwrap(), 36);
        assert!(check_channel(mode, Some(frequency(44)), &allowed).is_err());
        assert_eq!(mode.scan_order(allowed.clone(), 36), [36, 1, 44, 11, 161]);
    }
    for mode in [Mode::Share, Mode::Dedicated(Some(44))] {
        let current = (mode == Mode::Share).then_some(frequency(44));
        assert!(check_channel(mode, current, &[1, 36]).is_err());
        let first = check_channel(mode, current, &allowed).unwrap();
        assert_eq!(mode.scan_order(allowed.clone(), first), [44]);
    }
}

#[test]
fn dedicated_card_uses_a_permitted_receiver_hint_or_prefers_five_ghz() -> io::Result<()> {
    let mode = Mode::Dedicated(None);
    for (available, saved, expected) in [
        (vec![36, 1, 40, 11], None, vec![36, 1, 40, 11]),
        (vec![36, 1, 40, 11], Some(11), vec![11, 36, 1, 40]),
        (vec![1, 40, 11], Some(36), vec![40, 1, 11]),
        (vec![1, 40, 11], Some(52), vec![40, 1, 11]),
        (vec![6, 11], None, vec![6, 11]),
    ] {
        let first = check_channel(mode, None, &available)?;
        let mut scan = mode.scan_order(available, first);
        mode.prefer_saved(&mut scan, saved);
        assert_eq!(scan, expected);
    }
    assert!(check_channel(mode, None, &[]).is_err());
    assert!(check_channel(mode, Some(5180), &CHANNELS).is_err());
    Ok(())
}

#[test]
fn disconnected_sharing_prefers_five_ghz_and_keeps_a_saved_fallback() {
    use ReconnectChannel::{Candidate, Confirmed};
    for (mut channels, saved, first, order) in [
        (vec![36, 1, 40, 6], 6, Candidate, vec![36, 6, 1, 40]),
        (vec![36, 1, 40, 6], 40, Confirmed, vec![40, 36, 1, 6]),
        (vec![1, 6], 6, Confirmed, vec![6, 1]),
    ] {
        assert_eq!(
            Mode::Independent.prefer_saved(&mut channels, Some(saved)),
            first
        );
        assert_eq!(channels, order);
    }
}

#[test]
fn receiver_prefers_resume_then_saved_then_the_first_permitted_channel() {
    use ReconnectChannel::{Candidate, Confirmed};
    for (resume, saved, expected, first_channel) in [
        (Some(44), Some(1), 44, Confirmed),
        (Some(36), None, 36, Confirmed),
        (Some(52), Some(1), 1, Confirmed),
        (Some(52), Some(52), 36, Candidate),
        (None, Some(165), 165, Confirmed),
        (None, Some(36), 36, Confirmed),
        (None, Some(52), 36, Candidate),
        (None, None, 36, Candidate),
    ] {
        let mode = Mode::Receiver { ifindex: 7, resume };
        let first = check_channel(mode, None, &CHANNELS).unwrap();
        let mut scan = mode.scan_order(CHANNELS.to_vec(), first);
        assert_eq!(mode.prefer_saved(&mut scan, saved), first_channel);
        assert_eq!(scan[0], expected);
        assert!(CHANNELS.iter().all(|c| scan.contains(c)));
        assert_eq!(scan.len(), CHANNELS.len());
    }
}

#[test]
fn only_an_inactive_receiver_can_reuse_its_station_address() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("xax-flags-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let receiver = Mode::Receiver {
        ifindex: 7,
        resume: None,
    };
    let mac = [0x62, 0x45, 0xb4, 1, 2, 3];
    let mut station = Attributes::default();
    station.put(MAC, &mac);
    let check = |mode| check_address(mode, station.bytes(), mac, &dir);
    assert!(check(receiver).is_err());
    fs::write(dir.join("flags"), "0x1002\n")?;
    assert!(check(Mode::Share).is_err());
    assert!(check(Mode::Dedicated(Some(36))).is_err());
    check(receiver)?;
    fs::write(dir.join("flags"), "0x1003\n")?;
    assert!(check(receiver).is_err());
    fs::remove_dir_all(dir)
}

#[test]
fn adapter_uses_the_factory_identity_and_only_an_idle_permitted_channel() {
    // Same EEPROM as the simulated physical USB receiver.
    for address in [
        "6c:5d:3a:01:e7:81",
        "60:45:bd:01:e7:81",
        "62:45:bd:01:e7:81",
    ] {
        assert_eq!(
            receiver_address(address).unwrap(),
            [0x62, 0x45, 0xbd, 1, 0xe7, 0x81]
        );
    }
    for address in [
        "",
        "01:45:bd:01:e7:81",
        "00:00:00:00:00:00",
        "6c:5d:3a:1:e7:81",
        "6c:5d:3a:01:e7:81:ff",
    ] {
        assert!(receiver_address(address).is_err());
    }
    let mode = Mode::Receiver {
        ifindex: 7,
        resume: None,
    };
    assert_eq!(check_channel(mode, None, &CHANNELS).unwrap(), 36);
    assert_eq!(check_channel(mode, None, &[1, 149]).unwrap(), 149);
    assert_eq!(check_channel(mode, None, &[6]).unwrap(), 6);
    assert!(check_channel(mode, None, &[]).is_err());
    assert!(check_channel(mode, Some(5180), &CHANNELS).is_err());
    let resumed = Mode::Receiver {
        ifindex: 8,
        resume: Some(44),
    };
    assert_eq!(check_channel(resumed, None, &CHANNELS).unwrap(), 44);
    assert_eq!(check_channel(resumed, None, &[1, 36, 48]).unwrap(), 36);
    assert!(check_channel(resumed, Some(5220), &CHANNELS).is_err());
}

#[test]
fn generic_wake_capabilities_are_not_controller_triggers() {
    let mut data = Attributes::default();
    data.put(WOWLAN_TRIGGERS_SUPPORTED, &[]);
    assert_eq!(wake_support(&[]), wake_support(data.bytes()));
    let mut generic = Attributes::default();
    generic.put(1, &[]); // NL80211_WOWLAN_TRIG_ANY
    generic.put(4, &[0; 16]); // NL80211_WOWLAN_TRIG_PKT_PATTERN
    let mut data = Attributes::default();
    data.put(WOWLAN_TRIGGERS_SUPPORTED | 0x8000, generic.bytes());
    assert!(wake_support(data.bytes()).contains("no Xbox trigger"));
}

#[test]
fn one_mlo_link_uses_its_channel_width_and_both_station_addresses() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("xax-mlo-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("carrier"), "1\n")?;
    let mld = [2; 6];
    let address = [4; 6];
    let station = |width| {
        let mut link = Attributes::default();
        link.put(MLO_LINK_ID, &[3]);
        link.put(MAC, &address);
        link.number(FREQ, frequency(161));
        link.number(WIDTH, width);
        let mut links = Attributes::default();
        links.put(0x8004, link.bytes());
        let mut station = Attributes::default();
        station.number(IFTYPE, STATION);
        station.put(MAC, &mld);
        station.put(0x8000 | MLO_LINKS, links.bytes());
        station
    };
    let wide = station(3);
    let expected = Some(frequency(161));
    assert_eq!(active_frequency(wide.bytes(), &dir)?, expected);
    check_station(wide.bytes(), expected)?;
    assert!(check_station(wide.bytes(), None).is_err());
    assert!(check_station(wide.bytes(), Some(frequency(36))).is_err());
    assert!(check_station(station(6).bytes(), expected).is_err());
    for mac in [mld, address] {
        assert!(check_address(Mode::Share, wide.bytes(), mac, &dir).is_err());
    }
    check_address(Mode::Share, wide.bytes(), [6; 6], &dir)?;
    fs::write(dir.join("carrier"), "0\n")?;
    assert!(active_frequency(wide.bytes(), &dir).is_err());
    fs::remove_dir_all(dir)
}

#[test]
fn ambiguous_mlo_reports_are_neither_idle_nor_safe_to_share() {
    let mut link = Attributes::default();
    link.put(MLO_LINK_ID, &[0]);
    link.put(MAC, &[2; 6]);
    link.number(FREQ, frequency(36));
    link.number(WIDTH, 1);
    let nested = |index, link: &[u8]| {
        let mut list = Attributes::default();
        list.put(index, link);
        list
    };
    let list = nested(1, link.bytes());
    let reject = |links: &[u8], extra: &[(u16, u32)]| {
        let mut station = Attributes::default();
        station.number(IFTYPE, STATION);
        for &(id, value) in extra {
            station.number(id, value);
        }
        station.put(MLO_LINKS, links);
        assert!(check_station(station.bytes(), None).is_err());
        assert!(check_station(station.bytes(), Some(frequency(36))).is_err());
    };
    for n in 0..list.bytes().len() {
        reject(&list.bytes()[..n], &[]);
    }
    reject(list.bytes(), &[(FREQ, frequency(1))]);
    reject(list.bytes(), &[(WIDTH, 6)]);
    reject(list.bytes(), &[(MLO_LINKS, 0)]);
    reject(nested(2, link.bytes()).bytes(), &[]);
    reject(
        nested(1, &link.bytes()[..link.bytes().len() - 8]).bytes(),
        &[],
    );
    let mut second = Attributes::default();
    second.put(MLO_LINK_ID, &[1]);
    second.put(MAC, &[4; 6]);
    second.number(FREQ, frequency(1));
    second.number(WIDTH, 1);
    let both = [list.bytes(), nested(2, second.bytes()).bytes()].concat();
    reject(&both, &[(FREQ, frequency(36))]);
    reject(&both[..both.len() - 1], &[]);
    link.number(FREQ, frequency(36));
    reject(nested(1, link.bytes()).bytes(), &[]);
}

#[test]
fn a_station_reconnecting_during_setup_cannot_be_reserved_as_dedicated() {
    let mut station = Attributes::default();
    station.number(IFTYPE, STATION);
    check_station(station.bytes(), None).unwrap();
    station.number(FREQ, frequency(36));
    assert!(check_station(station.bytes(), None).is_err());
    assert!(check_station(station.bytes(), Some(frequency(44))).is_err());
    check_station(station.bytes(), Some(frequency(36))).unwrap();
}

#[test]
fn shared_ap_cannot_start_on_an_incompatible_frequency() {
    for ch in CHANNELS {
        assert_eq!(
            check_channel(Mode::Share, Some(frequency(ch)), &CHANNELS).unwrap(),
            ch
        );
        assert!(check_channel(Mode::Dedicated(Some(ch)), Some(frequency(ch)), &CHANNELS).is_err());
    }
    for freq in [None, Some(5260), Some(2417), Some(6135)] {
        assert!(check_channel(Mode::Share, freq, &CHANNELS).is_err());
    }
    assert_eq!(
        check_channel(Mode::Dedicated(Some(36)), None, &CHANNELS).unwrap(),
        36
    );
    assert!(check_channel(Mode::Dedicated(Some(52)), None, &CHANNELS).is_err());
}

#[test]
fn only_enabled_initiating_channels() {
    for flag in [None, Some(2), Some(3), Some(5), Some(16)] {
        let mut split = Attributes::default();
        split.put(BANDS, &[]);
        add_channel(&mut split, 36, flag.as_slice());
        assert_eq!(allowed(split.bytes(), 36), flag.is_none());
        assert!(!allowed(split.bytes(), 40));
    }
}

pub(super) fn combination(groups: &[(u32, &[u32])], total: u32, channels: u32) -> Attributes {
    let mut limits = Attributes::default();
    for (i, &(max, roles)) in groups.iter().enumerate() {
        let mut types = Attributes::default();
        for &role in roles {
            types.put(role as u16, &[]);
        }
        let mut limit = Attributes::default();
        limit.number(1, max);
        limit.put(2, types.bytes());
        limits.put(i as u16, limit.bytes());
    }
    let mut combo = Attributes::default();
    combo.put(1, limits.bytes());
    combo.number(2, total);
    combo.number(4, channels);
    combo
}

pub(super) fn radio(combos: &[&Attributes], software_monitor: bool) -> Attributes {
    let mut radio = Attributes::default();
    if software_monitor {
        let mut software = Attributes::default();
        software.put(MONITOR as u16, &[]);
        radio.put(SOFTWARE, software.bytes());
    }
    let mut all = Attributes::default();
    for (i, combo) in combos.iter().enumerate() {
        all.put(i as u16, combo.bytes());
    }
    radio.put(COMBINATIONS, all.bytes());
    radio
}

pub(super) fn profile(data: &[u8]) -> Radio<'_> {
    Radio {
        data,
        station: &[],
        channels: &[36],
    }
}

fn sharing(combos: &[&Attributes], software_monitor: bool) -> Sharing {
    profile(radio(combos, software_monitor).bytes()).support(Mode::Share, AP, 1)
}

#[test]
fn only_shared_sessions_use_a_distinct_concurrent_group_owner_role() {
    let ap_role = |mode, data: &[u8]| {
        capabilities::ModeSupport::read(profile(data), mode, SharedRole::Automatic).role
    };
    let station_ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
    let go = combination(&[(2, &[STATION, 8]), (1, &[P2P_GO]), (1, &[10])], 3, 2);
    let tx = |missing: Option<u16>| {
        let mut types = Attributes::default();
        let mut replies = Attributes::default();
        for frame in [0x10_u16, 0x30, 0x50, 0x70, 0xa0, 0xd0] {
            if Some(frame) != missing {
                replies.put(FRAME_TYPE, &frame.to_ne_bytes());
            }
        }
        types.put(P2P_GO as u16, replies.bytes());
        types.put(AP as u16, replies.bytes());
        types
    };
    let mut phy = radio(&[&station_ap, &go], true);
    phy.put(TX_FRAME_TYPES, tx(None).bytes());
    assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
    let mut supported = Attributes::default();
    for role in [STATION, AP, P2P_GO, MONITOR] {
        supported.put(role as u16, &[]);
    }
    phy.put(SUPPORTED, supported.bytes());
    assert_eq!(ap_role(Mode::Share, phy.bytes()), P2P_GO);
    assert_eq!(ap_role(Mode::Dedicated(None), phy.bytes()), AP);
    let receiver = Mode::Receiver {
        ifindex: 4,
        resume: Some(44),
    };
    assert_eq!(ap_role(receiver, phy.bytes()), AP);

    for frame in [0x10, 0x30, 0x50, 0x70, 0xa0] {
        let mut phy = radio(&[&station_ap, &go], true);
        phy.put(SUPPORTED, supported.bytes());
        assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
        phy.put(TX_FRAME_TYPES, tx(Some(frame)).bytes());
        assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
    }

    let mut constrained = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 2);
    constrained.put(3, &[]);
    for (candidate, software) in [
        (go, false),
        (constrained, true),
        (combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 1), true),
        (
            combination(&[(1, &[STATION]), (1, &[P2P_GO, AP])], 2, 2),
            true,
        ),
        (combination(&[(1, &[STATION, P2P_GO])], 2, 2), true),
        (combination(&[(1, &[STATION]), (1, &[8])], 2, 2), true),
    ] {
        let mut phy = radio(&[&station_ap, &candidate], software);
        phy.put(SUPPORTED, supported.bytes());
        phy.put(TX_FRAME_TYPES, tx(None).bytes());
        assert_eq!(ap_role(Mode::Share, phy.bytes()), AP);
    }
}

fn supports(combos: &[&Attributes], software_monitor: bool) -> bool {
    sharing(combos, software_monitor) != Sharing::Unsupported
}

#[test]
fn sharing_checks_beacon_interval_only_if_every_valid_combination_requires_a_match() {
    let roles = [(1, &[STATION][..]), (1, &[AP][..])];
    let mut constrained = combination(&roles, 2, 1);
    constrained.put(3, &[]);
    let invalid = combination(&roles, 1, 1);
    let support = sharing(&[&constrained, &invalid], true);
    assert_eq!(support, Sharing::MatchBeacon);
    assert!(support.check(&[], || Some(100)).is_ok());
    assert!(support.check(&[], || None).is_ok());
    assert!(support.check(&[], || Some(200)).is_err());

    let unrestricted = combination(&roles, 2, 1);
    let support = sharing(&[&constrained, &unrestricted], true);
    assert!(support.check(&[], || panic!("extra station query")).is_ok());
    assert!(
        Sharing::Unsupported
            .check(&[], || panic!("extra station query"))
            .is_err()
    );
}

#[test]
fn sharing_rejects_narrow_stations_but_allows_a_wider_primary_channel() {
    for width in 0..=13 {
        let mut station = Attributes::default();
        station.number(WIDTH, width);
        let result = Sharing::Supported.check(station.bytes(), || unreachable!());
        if (6..=12).contains(&width) {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NetworkDown);
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn sharing_checks_each_driver_combination_independently() {
    // Model the Linux iwlwifi/mvm and ath9k limits. These exercise
    // nl80211 admission only, before actual interface creation.
    const P2P: &[u32] = &[8, 9]; // client, group owner
    const DEVICE: &[u32] = &[10];
    let intel_dual = combination(&[(1, &[STATION]), (1, P2P), (1, DEVICE)], 3, 2);
    let intel_same = combination(&[(1, &[STATION]), (1, &[AP, 8, 9]), (1, DEVICE)], 3, 1);
    assert!(!supports(&[&intel_dual], true));
    assert!(supports(&[&intel_dual, &intel_same], true));
    assert!(!supports(&[&intel_dual, &intel_same], false));
    let ath9k = combination(&[(2048, &[STATION]), (8, &[AP, 7]), (1, P2P)], 2048, 1);
    assert!(supports(&[&ath9k], true));
    let ap_only = combination(&[(2, &[AP])], 2, 1);
    assert!(!supports(&[&intel_dual, &ap_only], true));
    let hardware_monitor = combination(&[(1, &[AP]), (2, &[STATION, MONITOR])], 3, 1);
    assert!(supports(&[&hardware_monitor], false));
}

#[test]
fn separate_and_shared_hardware_limits_respect_software_monitor() {
    for (max, roles, expected) in [
        (2, vec![(1, &[STATION][..]), (1, &[AP][..])], true),
        (2, vec![(2, &[STATION, AP][..])], true),
        (1, vec![(2, &[STATION, AP][..])], false),
        (2, vec![(1, &[STATION, AP][..])], false),
        (2, vec![(1, &[STATION][..])], false),
    ] {
        assert_eq!(supports(&[&combination(&roles, max, 1)], true), expected);
    }
}

#[test]
fn scan_restart_after_partial_start_requires_cleanup_and_prunes_revoked_channels() {
    use nix::libc::{EINVAL, EIO, ETIMEDOUT};
    let mut stopped = false;
    let tuned = restart_scan(
        40,
        &[36, 40, 1, 44],
        |ch| {
            if ch == 40 {
                Err(rate_error(ch, io::Error::from_raw_os_error(EINVAL), || {
                    stopped = true;
                    Ok(())
                }))
            } else {
                assert!(stopped);
                Ok(())
            }
        },
        || Ok(vec![40, 1, 44, 149]),
    )
    .unwrap();
    assert_eq!(tuned.channel, 1);
    assert_eq!(tuned.remaining, Some(vec![1, 44]));
    let cleanup = rate_error(40, io::Error::from_raw_os_error(EINVAL), || {
        Err(io::Error::from_raw_os_error(EIO))
    });
    assert_eq!(cleanup.raw_os_error(), Some(EIO));
    assert!(rejection(&cleanup).is_none());
    let uncertain = rate_error(40, io::Error::from_raw_os_error(ETIMEDOUT), || panic!());
    assert!(rejection(&uncertain).is_none());
}

#[test]
fn audio_channels_use_only_recent_cached_access_points() {
    let mut rows = Attributes::default();
    for (freq, age, signal) in [
        (5180, 10, -5_700i32),
        (5180, 11, -7_500),
        (2412, 20, -8_100),
        (5200, 25_000, -4_000),
        (6000, 0, -4_000),
    ] {
        let mut row = Attributes::default();
        row.number(2, freq);
        row.number(10, age);
        row.number(7, signal as u32);
        rows.put(47 | 0x8000, row.bytes());
    }
    let busy = nearby_channels(rows.bytes()).costs;
    assert_eq!(&busy[..2], &[11, 1]);
    assert!(busy[2..].iter().all(|&n| n == 0));
}
