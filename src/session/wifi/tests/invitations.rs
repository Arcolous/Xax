// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;

#[test]
fn only_invited_controller_can_associate_and_cancellation_removes_it() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
    let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
    let mut assoc = packet(FIRST, 0, &[0; 14]);
    s.wifi_packet(&mut request, Instant::now())?;
    s.wifi_packet(&mut assoc, Instant::now())?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.start_pairing(Instant::now())?;
    s.wifi_packet(&mut request, Instant::now())?;
    assert_eq!(*s.r.io.beacons.borrow(), [true, false]);
    let until = s.pair.until;
    s.wifi_packet(&mut request, Instant::now())?;
    s.wifi_packet(&mut packet(SECOND, 0x70, &[0x70, 1]), Instant::now())?;
    assert_eq!(s.pair.until, until);
    assert_eq!(s.pair.candidate, Some(FIRST));
    assert_eq!(s.r.io.frames.borrow().len(), 2);
    let mut status = vec![0, 0, 13, 0, 4, 0x80, 2, 0, 12, 0, 1, 0, 0];
    status.extend(&s.r.io.frames.borrow()[0]);
    s.wifi_packet(&mut status, Instant::now())?;
    assert_eq!(s.r.delivery.missed, 1);
    status[10] = 0;
    s.wifi_packet(&mut status, Instant::now())?;
    assert!(s.r.delivery.acknowledged);
    assert!(s.r.peers.is_empty());
    s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), Instant::now())?;
    s.wifi_packet(&mut assoc, Instant::now())?;
    assert_eq!(s.r.peers.len(), 1);
    assert_eq!(s.r.peers[&1].mac, FIRST);
    assert_eq!(&s.r.io.frames.borrow()[0][24..], wire::PAIR_RESPONSE);
    assert_eq!(&s.r.io.frames.borrow()[2][24..], wire::ASSOC_RESPONSE);
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    s.wifi_packet(&mut assoc, Instant::now())?;
    assert!(s.r.peers.is_empty());
    Ok(())
}

#[test]
fn pairing_retry_trial_rejects_a_remembered_receiver_and_unrelated_pad() -> io::Result<()> {
    let native = [0x62, 0x45, 0xbd, 4, 5, 6];
    let trial = pairing_lab::new_address(&std::env::temp_dir(), native, AP)?;
    assert_ne!(trial, AP);
    assert_ne!(trial, native);
    assert_eq!(&trial[..3], &native[..3]);
    let mut radio = Wifi::new(trial, vec![161], Recording::default());
    radio.trial_peers = Some(vec![FIRST]);
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    let addressed = |peer, kind, bytes: &[u8]| {
        let mut data = packet(peer, kind, bytes);
        data[12..18].copy_from_slice(&trial);
        data[24..30].copy_from_slice(&trial);
        data
    };
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    s.wifi_packet(&mut addressed(SECOND, 0x70, &[0x70, 1]), now)?;
    assert!(s.r.io.frames.borrow().is_empty());
    s.wifi_packet(&mut addressed(FIRST, 0x70, &[0x70, 1]), now)?;
    assert_eq!(
        s.r.io.frames.borrow()[0],
        wire::frame(0x70, trial, FIRST, &wire::PAIR_RESPONSE)
    );
    s.wifi_packet(&mut pairing_status(FIRST, 1, true), now)?;
    assert!(!s.r.delivery.acknowledged);
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
    let mut mixed = addressed(FIRST, 0, &[0; 14]);
    mixed[24..30].copy_from_slice(&AP);
    s.wifi_packet(&mut mixed, now)?;
    assert!(s.r.peers.is_empty());
    s.wifi_packet(&mut addressed(FIRST, 0, &[0; 14]), now)?;
    assert_eq!(s.r.peers[&1].mac, FIRST);
    assert_eq!(
        s.r.io.frames.borrow()[1],
        wire::frame(0x10, trial, FIRST, &wire::ASSOC_RESPONSE)
    );
    assert!(s.bonds.paired().is_empty());
    Ok(())
}

#[test]
fn pairing_retry_reports_only_present_tx_details() {
    let mut frame = wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE);
    frame[22..24].copy_from_slice(&(17u16 << 4).to_le_bytes());
    for (rt, rate, retries) in [
        (vec![0, 0, 10, 0, 0, 128, 0, 0, 1, 0], None, None),
        (vec![0, 0, 11, 0, 0, 128, 2, 0, 1, 0, 0], None, Some(0)),
        (vec![0, 0, 11, 0, 0, 128, 2, 0, 1, 0, 3], None, Some(3)),
        (
            vec![0, 0, 13, 0, 4, 128, 2, 0, 12, 0, 1, 0, 0],
            Some(12),
            Some(0),
        ),
        (
            vec![0, 0, 14, 0, 4, 128, 3, 0, 11, 0, 1, 0, 2, 7],
            Some(11),
            Some(7),
        ),
    ] {
        let mut packet = [rt.as_slice(), &frame].concat();
        let Kind::Sent(Reply::Pairing(tx), false) =
            frames::parse(&mut packet, AP, MonitorLayout::Reference)
                .unwrap()
                .kind
        else {
            panic!("missing pairing TX status");
        };
        assert_eq!(
            (tx.sequence, tx.rate_500kbps, tx.retries),
            (17, rate, retries)
        );
        if rate == Some(11) {
            assert!(tx.to_string().contains("5.5 Mb/s"));
        }
        assert_eq!(
            tx.to_string().contains("no rate data"),
            rate.is_none() && retries == Some(0)
        );
        packet[rt.len() + 22] |= 1; // nonzero fragment number
        assert!(frames::parse(&mut packet, AP, MonitorLayout::Reference).is_err());
    }
    for rt in [
        &[0, 0, 6, 0, 0, 128][..],            // truncated presence word
        &[0, 0, 10, 0, 0, 128, 2, 0, 1, 0],   // missing retry count
        &[0, 0, 10, 0, 0, 128, 0, 128, 1, 0], // unhandled extension
    ] {
        assert!(frames::parse(&mut [rt, &frame].concat(), AP, MonitorLayout::Reference).is_err());
    }
}

#[test]
fn pairing_station_power_on_requires_an_idle_eligible_card_and_an_open_window() -> io::Result<()> {
    use pairing::Support::*;
    let t = Instant::now();
    for support in [Receiver, ApOnly, MonitorRetry, Station] {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.pairing_support = [support; 2];
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([SECOND]));
        s.wifi_packet(&mut power_on_request(FIRST), t)?;
        s.start_pairing(t)?;
        let deadline = s.pair.until;
        let scan = s.pair.next_scan;
        for index in [4, 16, 24, 26, 37] {
            let mut different = power_on_request(FIRST);
            different[8 + index] ^= 1;
            s.wifi_packet(&mut different, t)?;
        }
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), t)?;
        s.wifi_packet(&mut power_on_request(FIRST), deadline)?;
        assert!(s.r.io.stations.borrow().is_empty());
        assert!(s.r.io.frames.borrow().is_empty());
        assert_eq!(s.pair.next_scan, scan);
        // A saved controller can reconnect normally. No setup work is
        // added for a second controller during that player's handshake.
        s.wifi_packet(&mut power_on_request(SECOND), t)?;
        assert!(s.clients.existing_slot(SECOND).is_some());
        s.wifi_packet(&mut power_on_request(FIRST), t)?;
        assert!(s.r.io.stations.borrow().is_empty());
        s.remove(1, "test")?;
        s.wifi_packet(&mut power_on_request(FIRST), t)?;
        assert_eq!(s.r.stations.hint, (support == Station).then_some(FIRST));
        assert_eq!(s.pair.until, deadline);
        assert!(s.pair.accepts(t));
        assert!(!s.bonds.admits(FIRST, t));
        s.end_pairing(status::PairingFeedback::Cancelled)?;
    }
    Ok(())
}

#[test]
fn pairing_station_power_on_never_reserves_the_invitation_or_renews_the_window() -> io::Result<()> {
    for finish in [
        "other", "missed", "cancel", "sleep", "expire", "reopen", "rejected",
    ] {
        let t = Instant::now();
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        s.start_pairing(t)?;
        let until = s.pair.until;
        for peer in [FIRST, FIRST, SECOND] {
            s.wifi_packet(&mut power_on_request(peer), t)?;
        }
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        assert!(s.r.io.frames.borrow().is_empty());
        assert_eq!(s.pair.candidate, None);
        assert_eq!(s.pair.until, until);
        assert_eq!(s.pair.retry_beacon, None);
        assert!(s.clients.0.is_empty());
        let request = |peer| packet(peer, 0x70, &[0x70, 1, 1]);
        match finish {
            "other" => {
                s.wifi_packet(&mut request(SECOND), t)?;
                assert_eq!(s.pair.candidate, Some(SECOND));
                assert!(!s.bonds.admits(FIRST, t));
                assert_eq!(&s.r.io.frames.borrow()[0][4..10], &SECOND);
            }
            "missed" => {
                s.wifi_packet(&mut request(FIRST), t)?;
                s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
                s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
                assert_eq!(s.pair.retry_beacon.map(|b| b.until), Some(until));
                assert_eq!(s.pair.restart_seconds(t), Some(60));
                s.wifi_packet(&mut request(FIRST), t)?;
                s.wifi_packet(&mut pairing_status(FIRST, 2, true), t)?;
            }
            "cancel" => s.end_pairing(status::PairingFeedback::Cancelled)?,
            "sleep" => s.prepare_sleep()?,
            "expire" => s.expire_pairing_delivery(until)?,
            "reopen" => s.start_pairing(until)?,
            "rejected" => {
                s.r.io.error.set(Some(nix::libc::EBUSY));
                s.wifi_packet(&mut request(FIRST), t)?;
                assert!(s.pair.accepts(t));
                assert!(!s.bonds.admits(FIRST, t));
            }
            _ => unreachable!(),
        }
        assert_eq!(s.r.stations.hint, None, "{finish}");
        assert_eq!(
            *s.r.io.stations.borrow(),
            [(FIRST, true), (FIRST, false)],
            "{finish}"
        );
    }
    Ok(())
}

#[test]
fn pairing_station_releases_a_new_hint_if_the_window_closed_during_setup() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, intel_card().card_policy(FULL_TX)] {
        let io = Recording {
            policy,
            ..Recording::default()
        };
        let mut stations = stations::Stations::default();
        // The caller checked the window before starting NEW_STATION.
        // Model the reply arriving right at the deadline without sleeping.
        assert!(!stations.prepare_hint(&io, FIRST, Instant::now())?);
        assert_eq!(*io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
        assert!(stations.hint.is_none() && stations.owned.is_empty());
    }
    Ok(())
}

#[test]
fn pairing_station_power_on_refusal_never_claims_an_existing_station() -> io::Result<()> {
    let t = Instant::now();
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
    s.start_pairing(t)?;
    s.r.io.station_error.set(Some(nix::libc::EEXIST));
    s.wifi_packet(&mut power_on_request(FIRST), t)?;
    s.wifi_packet(&mut power_on_request(FIRST), t)?;
    assert_eq!(s.r.stations.hint, None);
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), t)?;
    assert_eq!(s.pair.candidate, Some(FIRST));
    s.wifi_packet(&mut pairing_status(FIRST, 0, true), t)?;
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
    Ok(())
}

#[test]
fn pairing_station_belongs_only_to_the_invited_pad_and_is_always_released() -> io::Result<()> {
    for finish in [
        "ack",
        "association",
        "cancel",
        "suspend",
        "timeout",
        "reopen",
        "missed",
        "missing_status",
    ] {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let t = Instant::now();
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        let request = |peer| packet(peer, 0x70, &[0x70, 1, 1]);
        s.wifi_packet(&mut request(FIRST), t)?;
        assert!(s.r.io.frames.borrow().is_empty());
        s.start_pairing(t)?;
        let window = s.pair.until;
        s.wifi_packet(&mut request(FIRST), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        s.wifi_packet(&mut pairing_status(SECOND, 1, false), t)?;
        assert!(s.r.io.stations.borrow().is_empty());
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        assert_eq!(s.pair.retry_beacon.map(|b| b.until), Some(window));
        assert_eq!(s.r.delivery.sent, 2);
        let later = t + Duration::from_secs(25);
        s.expire_wifi(later)?;
        let view = s.snapshot(later);
        assert!(!view.pairing);
        assert_eq!(view.pairing_restart_seconds, Some(35));
        s.wifi_packet(&mut request(SECOND), later)?;
        s.wifi_packet(&mut packet(SECOND, 0, &[0; 14]), later)?;
        assert!(!s.bonds.admits(SECOND, later));
        assert_eq!(s.r.delivery.sent, 2);
        assert!(!s.pair.accepts(later));
        match finish {
            "cancel" => s.end_pairing(status::PairingFeedback::Cancelled)?,
            "reopen" => s.start_pairing(later)?,
            "suspend" => s.prepare_sleep()?,
            "timeout" => {
                s.expire_wifi(window)?;
            }
            _ => {
                s.wifi_packet(&mut request(FIRST), later)?;
                assert_eq!(s.r.delivery.sent, 3);
                assert_eq!(s.r.io.monitor_retries.get(), 1);
                assert_eq!(s.r.io.frames.borrow()[0], s.r.io.frames.borrow()[2]);
                assert_eq!(s.pair.retry_beacon, None);
                if finish == "missing_status" {
                    s.expire_wifi(window)?;
                } else if finish == "association" {
                    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), later)?;
                } else {
                    s.wifi_packet(&mut pairing_status(FIRST, 2, finish == "ack"), later)?;
                }
            }
        }
        assert_eq!(s.r.stations.hint, None, "{finish}");
        assert!(
            s.snapshot(later).pairing_restart_seconds.is_none(),
            "{finish}"
        );
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
        assert!(s.bonds.paired().is_empty());
        assert_eq!(s.snapshot(later).connected, 0);
    }
    Ok(())
}

#[test]
fn pairing_station_survives_monitor_refusal_and_delayed_feedback() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let t = Instant::now();
    let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
    s.start_pairing(t)?;
    let window = s.pair.until;
    let mut request = packet(FIRST, 0x70, &[0x70, 1]);
    s.wifi_packet(&mut request, t)?;
    s.r.io.error.set(Some(nix::libc::EOPNOTSUPP));
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
    let later = t + Duration::from_secs(7);
    s.expire_wifi(later)?;
    assert!(s.pair.retry_beacon.is_none());
    assert!(s.r.io.stations.borrow().is_empty());
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), later)?;
    assert_eq!(s.pair.retry_beacon.map(|b| b.until), Some(window));
    assert_eq!(s.r.stations.hint, Some(FIRST));
    s.wifi_packet(&mut request, later)?;
    s.wifi_packet(&mut pairing_status(FIRST, 2, true), later)?;
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    assert_eq!(s.r.io.frames.borrow().len(), 3);
    assert_eq!(s.r.stations.hint, None);
    Ok(())
}

#[test]
#[ignore = "requires Linux Unix socket writes"]
fn linux_status_wifi_pairing_station_explains_restart_before_completion() -> io::Result<()> {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::net::UnixStream;
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::Station; 2];
    let t = Instant::now();
    let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
    let (client, server) = UnixStream::pair()?;
    client.set_nonblocking(true)?;
    s.wait_for_pairing(t, server)?;
    s.wifi_packet(&mut power_on_request(FIRST), t)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), t)?;
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
    let mut line = String::new();
    let mut reader = BufReader::new(client);
    reader.read_line(&mut line)?;
    assert!(line.starts_with("INFO Prepared a directed reply."));
    line.clear();
    reader.read_line(&mut line)?;
    assert!(line.starts_with("INFO Controller address learned."));
    let deadline = s.pair.until;
    let (late, server) = UnixStream::pair()?;
    late.set_nonblocking(true)?;
    s.wait_for_pairing(t + Duration::from_secs(20), server)?;
    assert_eq!(s.pair.until, deadline);
    let mut reader = BufReader::new(late);
    line.clear();
    reader.read_line(&mut line)?;
    assert!(line.starts_with("INFO Controller address learned."));
    assert!(line.contains("40s left"));
    s.end_pairing(status::PairingFeedback::Cancelled)?;
    // The final control reply has no newline.
    let mut reply = [0; 4];
    reader.read_exact(&mut reply)?;
    assert_eq!(&reply, b"ERR ");
    Ok(())
}

#[test]
fn pairing_station_is_optional_and_never_claims_an_existing_entry() -> io::Result<()> {
    use nix::libc::{EEXIST, ENOSPC, EOPNOTSUPP};
    for (support, errno) in [
        (pairing::Support::Receiver, None),
        (pairing::Support::ApOnly, None),
        (pairing::Support::MonitorRetry, None),
        (pairing::Support::Station, Some(EEXIST)),
        (pairing::Support::Station, Some(EOPNOTSUPP)),
        (pairing::Support::Station, Some(ENOSPC)),
    ] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [support; 2];
        radio.io.station_error.set(errno);
        let t = Instant::now();
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        s.start_pairing(t)?;
        let mut request = packet(FIRST, 0x70, &[0x70, 1]);
        s.wifi_packet(&mut request, t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), t)?;
        assert!(s.r.stations.hint.is_none());
        s.wifi_packet(&mut request, t + Duration::from_secs(1))?;
        assert_eq!(s.r.delivery.sent, 3);
        s.end_pairing(status::PairingFeedback::Cancelled)?;
        assert_eq!(
            *s.r.io.stations.borrow(),
            errno.map(|_| (FIRST, true)).as_slice()
        );
    }
    Ok(())
}

#[test]
fn pairing_station_stops_on_uncertain_ownership_or_failed_removal() -> io::Result<()> {
    use nix::libc::{EINTR, EIO, ENOBUFS, ENOENT, ETIMEDOUT};
    for error in [ETIMEDOUT, EINTR, ENOBUFS, ENOENT, EIO] {
        let mut radio = Wifi::new(AP, vec![161], Recording::default());
        radio.pairing_support = [pairing::Support::Station; 2];
        let t = Instant::now();
        let mut s = Session::new(&mut radio, false, t, Bonds::fixture([]));
        s.start_pairing(t)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), t)?;
        s.wifi_packet(&mut pairing_status(FIRST, 0, false), t)?;
        let mut second = pairing_status(FIRST, 1, false);
        if matches!(error, ETIMEDOUT | EINTR | ENOBUFS) {
            s.r.io.station_error.set(Some(error));
            assert_eq!(
                s.wifi_packet(&mut second, t).unwrap_err().raw_os_error(),
                Some(error)
            );
            assert!(s.r.stations.hint.is_none());
            s.end_pairing(status::PairingFeedback::Cancelled)?;
            assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
        } else {
            s.wifi_packet(&mut second, t)?;
            s.r.io.station_error.set(Some(error));
            let result = s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), t);
            if error == ENOENT {
                result?;
                assert_eq!(s.r.stations.hint, None);
                assert_eq!(s.clients.existing_slot(FIRST), Some(1));
            } else {
                assert_eq!(result.unwrap_err().raw_os_error(), Some(error));
                assert_eq!(s.r.stations.hint, Some(FIRST));
                assert!(s.clients.existing_slot(FIRST).is_none());
            }
        }
        assert!(s.bonds.paired().is_empty());
    }
    Ok(())
}

#[test]
fn duplicate_pairing_status_cannot_spend_two_replies() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![36], Recording::default());
    let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
    let now = Instant::now();
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1, 1]), now)?;
    let mut missed = pairing_status(FIRST, 3, false);
    s.wifi_packet(&mut missed, now)?;
    s.wifi_packet(&mut missed, now)?;
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.r.delivery.missed, 1);
    Ok(())
}

#[test]
fn pairing_retry_is_reserved_for_one_device_and_stops_on_delivery() -> io::Result<()> {
    for ack in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        radio.pairing_support = [pairing::Support::MonitorRetry; 2];
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
        s.wifi_packet(&mut request, now)?;
        let deadline = s.pair.until;
        assert_eq!(s.r.io.monitor_retries.get(), 0);
        s.wifi_packet(&mut pairing_status(SECOND, 1, false), now)?;
        assert_eq!(s.r.delivery.sent, 1);
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
        assert_eq!(s.r.io.monitor_retries.get(), 1);
        assert_eq!(s.r.io.frames.borrow()[0], s.r.io.frames.borrow()[1]);
        assert_eq!(*s.r.io.beacons.borrow(), [true, false, true]);
        assert!(!s.pair.accepts(now));
        assert!(!s.snapshot(now).pairing);
        assert_eq!(s.pair.candidate, Some(FIRST));
        for kind in [0x40, 0x70, 0] {
            s.wifi_packet(&mut packet(SECOND, kind, &[0x70, 1, 1, 0]), now)?;
        }
        assert_eq!(s.r.io.frames.borrow().len(), 2);
        assert!(!s.bonds.admits(SECOND, now));
        s.wifi_packet(&mut packet(FIRST, 0x40, &[]), now)?;
        assert_eq!(
            &s.r.io.frames.borrow()[2][24..],
            &wire::beacon_frame(AP, 36, true)[24..]
        );
        if ack {
            s.wifi_packet(&mut pairing_status(FIRST, 2, true), now)?;
        } else {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        }
        assert_eq!(*s.r.io.beacons.borrow(), [true, false, true, false]);
        s.wifi_packet(&mut pairing_status(FIRST, 3, false), now)?;
        s.wifi_packet(&mut request, now)?;
        assert_eq!(s.r.delivery.sent, 2);
        assert_eq!(s.pair.until, deadline);
        assert!(s.bonds.paired().is_empty());
        assert_eq!(s.snapshot(now).connected, 0);
    }
    Ok(())
}

#[test]
fn pairing_retry_expires_on_the_original_window_or_cancellation_with_another_player()
-> io::Result<()> {
    for stop in ["cancel", "suspend", "window", "retry timeout", "last reply"] {
        let mut radio = Wifi::new(AP, vec![6], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([SECOND]));
        connect(&mut s, 1, SECOND, 1)?;
        let now = Instant::now();
        s.start_pairing(now)?;
        if stop == "window" {
            s.pair.until = now + Duration::from_secs(1);
        }
        let original = s.pair.until;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        let invitation = s.pair.until;
        s.wifi_packet(&mut pairing_status(FIRST, 4, false), now)?;
        assert!(s.pair.retry_beacon.is_some_and(|b| b.until <= original));
        assert_eq!(s.r.io.monitor_retries.get(), 0);
        assert_eq!(s.r.delivery.sent, 2);
        match stop {
            "cancel" => s.adapter_command("pair --stop", now, Vec::new())?,
            "suspend" => s.prepare_sleep()?,
            "last reply" => {
                let mut retry = packet(FIRST, 0x0870, &[0x70, 1]);
                s.wifi_packet(&mut retry, now)?;
                assert_eq!(s.r.delivery.sent, 2);
                s.wifi_packet(&mut retry, now + Duration::from_secs(1))?;
                assert_eq!(s.r.delivery.sent, 3);
            }
            _ => {
                let time = original.min(now + Duration::from_secs(6));
                s.wifi_packet(&mut packet(SECOND, 0x11c8, &[1, 0]), time)?;
                s.expire_wifi(time)?;
                assert!(s.bonds.invited(FIRST, time));
                assert_eq!(s.pair.until, invitation);
                s.wifi_packet(&mut pairing_status(FIRST, 5, false), time)?;
            }
        }
        assert_eq!(s.pair.retry_beacon, None);
        assert_eq!(s.r.io.beacons.borrow().last(), Some(&false));
        assert!(s.clients.0[&1].input_ready());
        assert!(s.r.io.changes.borrow().is_empty());
        if matches!(stop, "cancel" | "suspend") {
            assert!(!s.bonds.invited(FIRST, now));
            s.wifi_packet(&mut pairing_status(FIRST, 5, false), now)?;
            assert_eq!(s.r.io.beacons.borrow().last(), Some(&false));
        }
    }
    Ok(())
}

#[test]
fn pairing_monitor_first_compares_one_fast_submission_then_ap_fallback() -> io::Result<()> {
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::MonitorFirst; 2];
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    assert!(s.r.io.last_setup.get());
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), now)?;
    assert!(!s.r.io.last_setup.get());
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    assert_eq!(s.r.io.frames.borrow()[0], s.r.io.frames.borrow()[1]);
    Ok(())
}

#[test]
fn pairing_monitor_refusal_falls_back_and_missing_status_never_forces_retries() -> io::Result<()> {
    use pairing::Support::{ApOnly, MonitorRetry, Receiver};
    for (support, refusal) in [
        (Receiver, None),
        (MonitorRetry, Some(nix::libc::EOPNOTSUPP)),
        (MonitorRetry, Some(nix::libc::EAGAIN)),
        (MonitorRetry, None),
    ] {
        let mut radio = Wifi::new(AP, vec![36, 1], Recording::default());
        radio.pairing_support = [support; 2];
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        if support == MonitorRetry && refusal.is_none() {
            s.expire_wifi(now + Duration::from_secs(12))?;
            assert_eq!(s.r.io.monitor_retries.get(), 0);
            assert_eq!(s.r.delivery.sent, 1);
            assert!(s.bonds.invited(FIRST, now));
            continue;
        }
        s.r.io.error.set(refusal);
        s.wifi_packet(&mut pairing_status(FIRST, 1, false), now)?;
        if support == Receiver {
            assert_eq!(s.r.io.monitor_retries.get(), 0);
            assert_eq!(*s.r.io.beacons.borrow(), [true, false]);
        } else if refusal == Some(nix::libc::EAGAIN) {
            assert_eq!(s.r.delivery.sent, 1);
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
            assert_eq!(s.r.io.monitor_retries.get(), 2);
            assert_eq!(s.r.pairing_support(), MonitorRetry);
        } else {
            assert_eq!(s.r.io.monitor_retries.get(), 1);
            assert_eq!(s.r.pairing_support(), ApOnly);
            s.end_pairing(status::PairingFeedback::Cancelled)?;
            s.r.next_channel(false)?;
            assert_eq!(s.r.pairing_support(), MonitorRetry);
            s.r.restore_preferred_channel()?;
            assert_eq!(s.r.pairing_support(), ApOnly);
        }
        assert_eq!(s.r.delivery.sent, 2);
        assert_eq!(s.r.io.frames.borrow().len(), 2);
    }
    Ok(())
}

#[test]
fn pairing_retry_preserves_the_observed_late_association_without_inventing_an_ack() -> io::Result<()>
{
    // MT7922, shared channel 161. The pad knew our address, but Xax
    // had no saved entry for it. Replay host observations without sleeps.
    let mut radio = Wifi::new(AP, vec![161], Recording::default());
    radio.pairing_support = [pairing::Support::MonitorRetry; 2];
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let mut s = Session::new(&mut radio, false, start, Bonds::fixture([SECOND]));
    s.start_pairing(start)?;
    let request = |seq: u16| {
        let mut frame = packet(FIRST, 0x70, &[0x70, 1]);
        frame[30..32].copy_from_slice(&(seq << 4).to_le_bytes());
        frame
    };
    s.wifi_packet(&mut request(7), start)?;
    s.wifi_packet(&mut pairing_status(FIRST, 0, false), at(11))?;
    s.wifi_packet(&mut pairing_status(FIRST, 1, false), at(22))?;
    s.expire_wifi(at(6_000))?;
    assert!(s.pair.retry_beacon.is_none());
    s.wifi_packet(&mut request(8), at(16_235))?;
    s.wifi_packet(&mut pairing_status(FIRST, 2, false), at(16_245))?;
    assert_eq!(s.r.delivery.missed, 3);
    s.expire_wifi(at(18_636))?;
    assert!(s.bonds.invited(FIRST, at(18_636)));
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), at(18_636))?;
    assert!(!s.r.delivery.acknowledged);
    assert_eq!(s.r.peers[&1].mac, FIRST);
    assert!(s.bonds.credential(FIRST).is_none());
    assert!(s.bonds.credential(SECOND).is_some());
    assert_eq!(s.snapshot(at(18_636)).connected, 0);
    Ok(())
}

#[test]
fn explicit_delivery_failures_are_bounded_and_late_association_wins() -> io::Result<()> {
    for late in [false, true] {
        let mut radio = Wifi::new(AP, vec![36], Recording::default());
        let mut s = Session::new(&mut radio, false, Instant::now(), Bonds::fixture([]));
        s.start_pairing(Instant::now())?;
        let mut request = packet(FIRST, 0x70, &[0x70, 1, 1]);
        s.wifi_packet(&mut request, Instant::now())?;
        for seq in [4095, 4095, 0] {
            s.wifi_packet(&mut pairing_status(FIRST, seq, false), Instant::now())?;
        }
        // Even if the controller was already off channel for the first
        // exchange, the next request still gets a reply.
        assert_eq!(s.r.io.frames.borrow().len(), 2);
        let repeat = Instant::now() + Duration::from_millis(100);
        assert!(!s.expire_wifi(repeat)?);
        assert_eq!(s.pair.candidate, Some(FIRST));
        s.wifi_packet(&mut request, repeat)?;
        for _ in 0..3 {
            s.wifi_packet(&mut pairing_status(FIRST, 1, false), repeat)?;
        }
        s.wifi_packet(&mut request, repeat)?;
        assert_eq!(s.r.io.frames.borrow().len(), 3);
        // Real controller associations have followed pairing by up to
        // 2.87 seconds. A negative TX report alone must not reject these.
        let waiting = repeat + Duration::from_millis(2800);
        assert!(!s.expire_wifi(waiting)?);
        assert_eq!(s.pair.candidate, Some(FIRST));
        if late {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), waiting)?;
            // Losing the first association must not resume retries or
            // cancel the original invitation.
            s.wifi_packet(&mut packet(FIRST, 0xa0, &[1, 0]), waiting)?;
            assert!(s.r.peers.is_empty());
        }
        let after_grace = repeat + Duration::from_secs(6);
        assert!(!s.expire_wifi(after_grace)?);
        assert_eq!(s.pair.candidate.is_some(), late);
        if late {
            s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), after_grace)?;
            assert_eq!(s.r.peers[&1].mac, FIRST);
        }
        assert_eq!(
            matches!(s.pair.feedback, Some(status::PairingFeedback::Failed)),
            !late
        );
    }
    Ok(())
}

fn intel_pairing_radio() -> Wifi<Recording> {
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy: intel_43f0().card_policy(FULL_TX),
            ..Recording::default()
        },
    );
    radio.pairing_support = pairing::Support::select(Mode::Share, FULL_TX);
    radio
}

#[test]
fn pairing_station_blocks_diagnostics_through_verification_and_recovery() -> io::Result<()> {
    let mut radio = intel_pairing_radio();
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    assert!(!s.snapshot(now).busy_for_diagnostics());
    s.start_pairing(now)?;
    assert!(s.snapshot(now).busy_for_diagnostics());

    // Admission closes on the first reply, before there is a device to list.
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    let invited = s.snapshot(now);
    assert!(!invited.pairing && invited.devices.is_empty());
    assert!(invited.busy_for_diagnostics());

    s.wifi_packet(&mut pairing_status(FIRST, 14, false), now)?;
    s.wifi_packet(&mut pairing_status(FIRST, 15, false), now)?;
    let restart = s.snapshot(now);
    assert!(restart.devices.is_empty() && restart.pairing_restart_seconds.is_some());
    assert!(restart.busy_for_diagnostics());

    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    let later = now + Duration::from_secs(2);
    let peer = s.r.peers.get_mut(&1).unwrap();
    peer.polls = 247;
    peer.last_seen = later;
    s.expire_wifi(later)?;
    let resync = s.snapshot(later);
    assert!(resync.devices.is_empty() && resync.pairing_resync_seconds.is_some());
    assert!(resync.busy_for_diagnostics());

    s.end_pairing(status::PairingFeedback::Cancelled)?;
    assert!(!s.snapshot(later).busy_for_diagnostics());
    Ok(())
}

#[test]
fn intel_first_reply_reuses_directed_hints_without_selecting_a_pad_before_sync() -> io::Result<()> {
    for target in [FIRST, SECOND] {
        let now = Instant::now();
        let mut radio = intel_pairing_radio();
        radio.diagnostic = true;
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([FIRST]));
        s.start_pairing(now)?;
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), now)?;
        assert!(s.r.io.stations.borrow().is_empty());
        for _ in 0..2 {
            s.wifi_packet(&mut power_on_request(FIRST), now)?;
        }
        assert_eq!(s.r.stations.hint, Some(FIRST));
        assert!(s.r.io.frames.borrow().is_empty() && s.clients.0.is_empty());
        assert!(s.r.target.is_none() && s.pair.candidate.is_none());
        assert!(!s.bonds.invited(FIRST, now));
        s.wifi_packet(&mut packet(target, 0x70, &[0x70, 1]), now)?;
        assert_eq!(s.r.target, Some(target));
        assert_eq!(s.pair.candidate, Some(target));
        assert_eq!(s.r.stations.hint, (target == FIRST).then_some(FIRST));
        assert_eq!(
            *s.r.io.frames.borrow(),
            [wire::frame(0x70, AP, target, &wire::PAIR_RESPONSE)]
        );
        s.wifi_packet(&mut pairing_status(target, 1, true), now)?;
        assert!(s.r.stations.owned.is_empty() && s.pair.retry_beacon.is_none());
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
    }
    Ok(())
}

#[test]
fn intel_first_reply_requires_an_eligible_band_and_valid_window() -> io::Result<()> {
    use pairing::Support::*;
    for support in [Receiver, ApOnly, MonitorRetry, MonitorFirst, Station] {
        let now = Instant::now();
        let mut radio = intel_pairing_radio();
        radio.pairing_support = [Station, support];
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        let mut request = packet(FIRST, 0x70, &[0x70, 1]);
        s.wifi_packet(&mut request, now)?;
        s.start_pairing(now)?;
        s.wifi_packet(&mut request, s.pair.until)?;
        assert!(s.r.io.stations.borrow().is_empty() && s.r.io.frames.borrow().is_empty());
        s.wifi_packet(&mut request, now)?;
        assert_eq!(s.r.stations.hint, (support == Station).then_some(FIRST));
        assert_eq!(s.r.delivery.sent, 1);
        s.end_pairing(status::PairingFeedback::Cancelled)?;
        assert!(s.r.stations.owned.is_empty());
        assert_eq!(
            s.r.io.stations.borrow().len(),
            if support == Station { 2 } else { 0 }
        );
    }
    Ok(())
}

#[test]
fn intel_first_station_refusal_preserves_ap_delivery_and_an_uncertain_add_stops() -> io::Result<()>
{
    use nix::libc::{EEXIST, ENOSPC, EOPNOTSUPP, ETIMEDOUT};
    for errno in [EEXIST, ENOSPC, EOPNOTSUPP, ETIMEDOUT] {
        let now = Instant::now();
        let mut radio = intel_pairing_radio();
        radio.io.station_error.set(Some(errno));
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        let result = s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now);
        if errno == ETIMEDOUT {
            assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
            assert!(s.r.io.frames.borrow().is_empty() && !s.bonds.admits(FIRST, now));
        } else {
            result?;
            assert_eq!(
                *s.r.io.frames.borrow(),
                [wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE)]
            );
            assert_eq!(s.pair.candidate, Some(FIRST));
            s.wifi_packet(&mut pairing_status(FIRST, 1, true), now)?;
        }
        s.end_pairing(status::PairingFeedback::Cancelled)?;
        assert!(s.r.stations.hint.is_none() && s.r.stations.owned.is_empty());
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
    }
    Ok(())
}

#[test]
fn intel_unconfirmed_first_reply_releases_station_and_limits_setup_to_once() -> io::Result<()> {
    for errno in [nix::libc::EBUSY, nix::libc::ETIMEDOUT] {
        let now = Instant::now();
        let mut radio = intel_pairing_radio();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        s.start_pairing(now)?;
        let scan = s.pair.next_scan;
        for _ in 0..2 {
            s.r.io.error.set(Some(errno));
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
            assert!(s.pair.accepts(now) && !s.bonds.admits(FIRST, now));
            assert_eq!(s.r.delivery.sent, 0);
            assert_eq!(s.pair.next_scan, scan);
            assert!(s.r.stations.owned.is_empty());
        }
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        assert_eq!(s.pair.candidate, Some(FIRST));
        assert_eq!(s.r.delivery.sent, 1);
        assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true), (FIRST, false)]);
    }
    Ok(())
}

fn missed_then_associated(s: &mut Session<Wifi<Recording>>, now: Instant) -> io::Result<u8> {
    s.start_pairing(now)?;
    s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
    assert_eq!(s.r.stations.hint, Some(FIRST));
    s.wifi_packet(&mut pairing_status(FIRST, 14, false), now)?;
    assert!(s.pair.retry(now).is_none());
    s.wifi_packet(&mut pairing_status(FIRST, 15, false), now)?;
    assert_eq!(s.r.stations.hint, Some(FIRST));
    assert_eq!(*s.r.io.stations.borrow(), [(FIRST, true)]);
    assert_eq!(s.pair.restart_seconds(now), Some(60));
    assert_eq!(s.pair.resync_seconds(now), None);
    s.wifi_packet(&mut power_on_request(FIRST), now)?;
    assert!(s.r.stations.owned.is_empty());
    assert!(s.pair.retry_beacon.is_none());
    let slot = s.clients.existing_slot(FIRST).unwrap();
    assert_eq!(s.r.peers[&slot].delivery, ControllerDelivery::HostManaged);
    assert!(s.r.io.policy.driver_rate);
    poll(s, FIRST)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xc8);
    Ok(slot)
}

#[test]
#[ignore = "requires Linux Unix socket writes"]
fn linux_status_wifi_pairing_station_resync_replaces_restart_for_existing_and_late_waiters()
-> io::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixStream;
    let mut radio = intel_pairing_radio();
    let now = Instant::now();
    let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
    let (client, server) = UnixStream::pair()?;
    client.set_nonblocking(true)?;
    s.wait_for_pairing(now, server)?;
    missed_then_associated(&mut s, now)?;
    let mut lines = BufReader::new(client).lines();
    assert!(lines.next().unwrap()?.contains("off and back on"));
    s.wifi_packet(
        &mut packet(FIRST, 0xa0, &[1, 0]),
        now + Duration::from_secs(3),
    )?;
    let line = lines.next().unwrap()?;
    assert!(line.starts_with("INFO Hold sync again on the same controller"));
    assert!(line.contains("57s left") && !line.contains("off and back on"));
    let (late, server) = UnixStream::pair()?;
    late.set_nonblocking(true)?;
    s.wait_for_pairing(now + Duration::from_secs(8), server)?;
    let late = BufReader::new(late).lines().next().unwrap()?;
    assert_eq!(late, line.replace("57s", "52s"));
    Ok(())
}

#[test]
fn missed_pairing_resync_only_retires_the_invited_unverified_link() -> io::Result<()> {
    let mut radio = intel_pairing_radio();
    let mut s = Session::new(
        &mut radio,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    connect(&mut s, 1, SECOND, 2)?;
    let saved = s.bonds.credential(FIRST);
    let now = Instant::now();
    let slot = missed_then_associated(&mut s, now)?;
    let deadline = s.pair.until;
    let later = now + Duration::from_secs(2);
    s.r.peers.get_mut(&1).unwrap().last_seen = later;
    let peer = s.r.peers.get_mut(&slot).unwrap();
    peer.polls = 128;
    peer.last_seen = later;
    s.expire_wifi(later - Duration::from_millis(1))?;
    assert!(s.r.peers.contains_key(&slot));
    s.expire_wifi(later)?;
    assert_eq!(s.r.io.frames.borrow().last().unwrap()[0], 0xa0);
    assert_eq!(s.r.stations.hint, Some(FIRST));
    let view = s.snapshot(later);
    assert!(!view.pairing);
    assert_eq!(view.pairing_restart_seconds, None);
    assert_eq!(view.pairing_resync_seconds, Some(58));
    let tray = s.controllers(later);
    assert_eq!(tray.restart_seconds, None);
    assert_eq!(tray.resync_seconds, Some(58));
    assert_eq!(
        s.pair.resync_seconds(now + Duration::from_millis(59999)),
        Some(1)
    );
    assert_eq!(s.pair.resync_seconds(now + Duration::from_secs(60)), None);
    assert_eq!(s.pair.until, deadline);
    assert!(s.bonds.credential(FIRST) == saved);
    assert!(s.bonds.invited(FIRST, later) && !s.pair.accepts(later));
    assert!(s.clients.0[&1].connected());
    assert_eq!(s.clients.0.len(), 1);

    // A stale power-on request cannot eat the last sync opportunity.
    let unrelated = [0x7e, 3, 4, 5, 6, 7];
    s.wifi_packet(&mut power_on_request(FIRST), later)?;
    s.wifi_packet(&mut packet(unrelated, 0x70, &[0x70, 1]), later)?;
    s.wifi_packet(&mut pairing_status(FIRST, 15, false), later)?;
    assert!(!s.bonds.admits(unrelated, later));
    assert_eq!(s.r.delivery.sent, 2);
    assert_eq!(s.r.stations.hint, Some(FIRST));
    assert!(s.clients.existing_slot(FIRST).is_none());
    for _ in 0..2 {
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), later)?;
    }
    assert_eq!(s.r.delivery.sent, 3);
    assert_eq!(s.r.io.monitor_retries.get(), 1);
    assert!(s.pair.retry_beacon.is_none());
    s.wifi_packet(&mut pairing_status(FIRST, 16, true), later)?;
    assert!(s.r.stations.owned.is_empty());
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), later)?;
    assert!(s.clients.existing_slot(FIRST).is_some());
    assert!(s.clients.0[&1].connected());
    assert_eq!(s.pair.until, deadline);
    Ok(())
}

#[test]
fn missed_pairing_accepts_fresh_sync_during_polls_and_recovers_from_busy_ap() -> io::Result<()> {
    for busy in [false, true] {
        let now = Instant::now();
        let mut radio = intel_pairing_radio();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        missed_then_associated(&mut s, now)?;
        s.wifi_packet(&mut packet(FIRST, 0x0870, &[0x70, 1]), now)?;
        assert_eq!(s.r.delivery.sent, 2);
        assert_eq!(s.r.peers.len(), 1);
        s.r.io.frames.borrow_mut().clear();
        if busy {
            s.r.io.error.set(Some(nix::libc::EBUSY));
        }
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        if busy {
            assert_eq!(s.r.delivery.sent, 2);
            assert_eq!(s.pair.restart_seconds(now), None);
            assert_eq!(s.pair.resync_seconds(now), Some(60));
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        }
        assert_eq!(s.r.delivery.sent, 3);
        assert_eq!(
            *s.r.io.frames.borrow(),
            [wire::frame(0x70, AP, FIRST, &wire::PAIR_RESPONSE)]
        );
        assert!(s.r.peers.is_empty() && s.bonds.paired().is_empty());
        s.wifi_packet(&mut pairing_status(FIRST, 16, false), now)?;
        s.wifi_packet(&mut power_on_request(FIRST), now)?;
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), now)?;
        assert_eq!(s.r.delivery.sent, 3);
        assert!(s.clients.existing_slot(FIRST).is_some());
    }
    Ok(())
}

#[test]
fn missed_pairing_resync_requires_two_misses_and_no_setup_progress() -> io::Result<()> {
    for case in [
        "few polls",
        "idle",
        "late ack",
        "missing status",
        "setup",
        "hello",
        "expired",
    ] {
        let mut radio = intel_pairing_radio();
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        let slot = missed_then_associated(&mut s, now)?;
        let later = now + Duration::from_secs(if case == "expired" { 60 } else { 2 });
        let peer = s.r.peers.get_mut(&slot).unwrap();
        peer.polls = if case == "few polls" { 127 } else { 252 };
        peer.last_seen = if case == "idle" { now } else { later };
        match case {
            "late ack" => s.wifi_packet(&mut pairing_status(FIRST, 14, true), now)?,
            "missing status" => s.r.delivery.missed = 1,
            "setup" => peer.last_setup_seq[0] = Some(1),
            "hello" => s.wifi_packet(
                &mut packet(FIRST, 0x1188, &hello(0, 0x045e, 0x02d1, [1, 1, 279, 2])),
                later,
            )?,
            _ => (),
        }
        s.expire_wifi(later)?;
        if !matches!(case, "few polls" | "idle") {
            s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), later)?;
        }
        assert!(s.r.peers.contains_key(&slot), "{case}");
        assert_eq!(s.r.delivery.sent, 2, "{case}");
        assert!(s.pair.retry_beacon.is_none());
    }
    Ok(())
}

#[test]
fn missed_pairing_resync_expires_or_cancels_without_extending_the_invitation() -> io::Result<()> {
    for cancel in [false, true] {
        let mut radio = intel_pairing_radio();
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        let slot = missed_then_associated(&mut s, now)?;
        let later = now + Duration::from_secs(2);
        let peer = s.r.peers.get_mut(&slot).unwrap();
        peer.polls = 252;
        peer.last_seen = later;
        s.expire_wifi(later)?;
        assert_eq!(s.r.stations.hint, Some(FIRST));
        let until = s.pair.retry_beacon.unwrap().until;
        if cancel {
            s.end_pairing(status::PairingFeedback::Cancelled)?;
        } else {
            s.expire_wifi(until)?;
        }
        assert_eq!(s.pair.candidate, None);
        assert!(s.pair.retry_beacon.is_none() && s.r.stations.owned.is_empty());
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), until)?;
        assert_eq!(s.r.delivery.sent, 2);
        assert!(!s.bonds.admits(FIRST, later));
    }
    Ok(())
}

#[test]
fn missed_pairing_preserves_one_sync_if_the_unused_link_drops_first() -> io::Result<()> {
    for silent in [false, true] {
        let mut radio = intel_pairing_radio();
        let now = Instant::now();
        let mut s = Session::new(&mut radio, false, now, Bonds::fixture([]));
        let slot = missed_then_associated(&mut s, now)?;
        let deadline = s.pair.until;
        let mut disconnect = packet(FIRST, 0xa0, &[1, 0]);
        s.wifi_packet(&mut disconnect, now - Duration::from_millis(1))?;
        assert!(s.r.peers.contains_key(&slot));
        assert!(s.pair.retry_beacon.is_none());
        let later = now + Duration::from_secs(5);
        if silent {
            s.expire_wifi(later)?;
        } else {
            s.wifi_packet(&mut disconnect, later)?;
        }
        assert!(s.r.peers.is_empty());
        assert_eq!(s.r.stations.hint, Some(FIRST));
        assert!(s.r.delivery.waiting_for_sync(later));
        assert_eq!(s.pair.resync_seconds(later), Some(55));
        s.wifi_packet(&mut packet(FIRST, 0x70, &[0x70, 1]), later)?;
        assert_eq!(s.r.delivery.sent, 3);
        assert_eq!(s.pair.until, deadline);
        assert!(!s.pair.accepts(later));
        assert!(s.bonds.paired().is_empty());
    }
    Ok(())
}
