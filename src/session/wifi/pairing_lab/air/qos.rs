// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Closed-beacon trial of the normal monitor injection path. The only
//! destination is our independent USB radio. No keys are installed.
use super::*;
use crate::session::wifi::{frames::CaptureRate, timing::Samples};
use std::{collections::BTreeMap, fmt};

const LONG_SAMPLES: u8 = 100;
const OBSERVATION: Duration = Duration::from_millis(60);

// Separate from the management observer. Admit only first transmissions
// of short, unprotected FromDS QoS data or null frames between these radios.
fn filter(fd: &OwnedFd, mac: Mac, target: Mac) -> io::Result<()> {
    use libc::{
        BPF_ALU, BPF_H, BPF_IND, BPF_JEQ, BPF_JGT, BPF_JMP, BPF_K, BPF_LD, BPF_LEN, BPF_RET,
        BPF_SUB, BPF_W, BPF_X,
    };
    let drop = op(BPF_RET | BPF_K, 0, 0, 0);
    let mut code = socket::radiotap_filter();
    code.extend([
        op(BPF_LD | BPF_H | BPF_IND, 0, 0, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0x8802, 2, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0xc802, 1, 0),
        drop,
    ]);
    for (offset, addr) in [(4, target), (10, mac), (16, mac)] {
        let first = u32::from_be_bytes(addr[..4].try_into().unwrap());
        let last = u16::from_be_bytes([addr[4], addr[5]]);
        code.extend([
            op(BPF_LD | BPF_W | BPF_IND, offset, 0, 0),
            op(BPF_JMP | BPF_JEQ | BPF_K, first, 1, 0),
            drop,
            op(BPF_LD | BPF_H | BPF_IND, offset + 4, 0, 0),
            op(BPF_JMP | BPF_JEQ | BPF_K, last.into(), 1, 0),
            drop,
        ]);
    }
    // Require a complete QoS header and at most alignment, Identify and FCS.
    code.extend([
        op(BPF_LD | BPF_H | BPF_IND, 24, 0, 0),
        op(BPF_LD | BPF_W | BPF_LEN, 0, 0, 0),
        op(BPF_ALU | BPF_SUB | BPF_X, 0, 0, 0),
        op(BPF_JMP | BPF_JGT | BPF_K, 26 + 2 + 4 + 4, 0, 1),
        drop,
        op(BPF_RET | BPF_K, u32::MAX, 0, 0),
    ]);
    socket::attach_filter(fd, &mut code)
}

impl fmt::Display for CaptureRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Basic(rate) => write!(f, "{} Mb/s", f32::from(rate) / 2.0),
            Self::Ht {
                index,
                bandwidth,
                short_gi,
            } => {
                let width = match bandwidth {
                    Some(0) => "20",
                    Some(1) => "40",
                    Some(2) => "20L",
                    Some(3) => "20U",
                    _ => "?",
                };
                let gi = match short_gi {
                    Some(true) => "short",
                    Some(false) => "long",
                    None => "unknown",
                };
                write!(f, "HT{width} MCS {index} {gi} GI")
            }
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

// A delayed null from a previous submission can also disagree on sequence.
// Count each difference once per observation window and keep waiting for
// the exact frame. Never use a near match as a delivery or latency sample.
#[derive(Default, Debug, PartialEq, Eq)]
struct Changes {
    sequence: bool,
    tid: bool,
    other_qos: bool,
}

fn observe(data: &[u8], expected: &[u8], changes: &mut Changes) -> Option<CaptureRate> {
    let (rt, frame) = observed(data)?;
    let (hdr, body) = frame.split_first_chunk::<26>()?;
    let (sent, payload) = expected.split_first_chunk::<26>()?;
    // Firmware may update Duration. Ignore only declared padding and FCS.
    let body = if rt.flags & 0x20 != 0 && !body.is_empty() {
        body.get(2..)?
    } else {
        body
    };
    if hdr[..2] != sent[..2]
        || hdr[4..22] != sent[4..22]
        || hdr[22] & 15 != sent[22] & 15
        || body != payload
    {
        return None;
    }
    if hdr[22..] == sent[22..] {
        return Some(rt.capture_rate);
    }
    changes.sequence |= hdr[22..24] != sent[22..24];
    changes.tid |= (hdr[24] ^ sent[24]) & 15 != 0;
    changes.other_qos |= (hdr[24] ^ sent[24]) & 0xf0 != 0 || hdr[25] != sent[25];
    None
}

fn closed_beacon(data: &[u8], mac: Mac, channel: u8) -> bool {
    sample(data, mac, mac, &[])
        .is_some_and(|s| s.event == Event::Beacon(false, channel) && !s.retry)
}

pub(super) fn measure(
    plan: Plan,
    passive: &Plan,
    monitor: u32,
    target: Mac,
    stop: &AtomicBool,
    long: bool,
) -> io::Result<()> {
    let mac = plan.mac;
    let channel = plan.scan[0];
    let beacons = socket::Socket::filtered_fd(monitor, |fd| super::filter(fd, mac, mac, &[]))?;
    let rx = socket::Socket::filtered_fd(monitor, |fd| filter(fd, mac, target))?;
    let io = socket::Socket::bind(plan.start()?, mac)?;
    if io.policy().delivery == ControllerDelivery::DriverUapsd {
        io.station(target, Some(1))?;
    }
    let mut peer = Peer::new(mac, target, io.policy().delivery);
    let (count, seconds) = if long { (LONG_SAMPLES, 65) } else { (3, 8) };
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut complete = true;
    for setup in [true, false] {
        peer.setup = setup;
        let mode = if setup { "setup" } else { "play" };
        for command in [false, true] {
            let kind = if command { "Identify" } else { "empty" };
            let mut rates = BTreeMap::<CaptureRate, usize>::new();
            let mut submissions = Samples::new();
            let mut observations = Samples::new();
            let (mut sequence, mut tid, mut other_qos) = (0, 0, 0);
            for id in 1..=count {
                let mut frame = if command {
                    // Keep the two longer Identify series distinguishable.
                    let id = if long && !setup { count + id } else { id };
                    peer.encode(mac, false, &crate::gip::packet(4, SYSTEM, id, &[]))?
                } else {
                    peer.null.to_vec()
                };
                observe_until(&beacons, stop, deadline, |data, _| {
                    closed_beacon(data, mac, channel).then_some(())
                })?
                .ok_or_else(|| io::Error::other("missing closed beacon"))?;
                io.interfaces.check()?;
                if passive.observer_address(monitor)? != target {
                    return Err(io::Error::other("USB observer changed"));
                }
                if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let start = Instant::now();
                let until = start + OBSERVATION;
                if until > deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                peer.transmit(&io, &mut frame)?;
                let submitted = start.elapsed();
                let mut changes = Changes::default();
                let observed = observe_until(&rx, stop, until, |data, now| {
                    observe(data, &frame, &mut changes)
                        .map(|rate| (now.duration_since(start), rate))
                })?;
                submissions.push(submitted);
                sequence += usize::from(changes.sequence);
                tid += usize::from(changes.tid);
                other_qos += usize::from(changes.other_qos);
                if let Some((delay, rate)) = observed {
                    observations.push(delay);
                    *rates.entry(rate).or_default() += 1;
                }
                if !long {
                    let delay = observed.map_or_else(
                        || "no match".to_owned(),
                        |(delay, _)| format!("{} µs", delay.as_micros()),
                    );
                    println!(
                        "{mode} {kind} · submitted {} µs · USB observation {delay}",
                        submitted.as_micros()
                    );
                }
            }
            let seen = rates.values().sum::<usize>();
            println!("{mode} {kind} · {seen}/{count} observed");
            println!(
                "  Possible rewrites by window · sequence {sequence} · TID {tid} · other QoS {other_qos}"
            );
            for (rate, n) in rates {
                println!("  USB rate {rate} · {n} exact matches");
            }
            if long {
                println!("  Submission · {}", submissions.summary());
                println!("  USB observation · {}", observations.summary());
            }
            complete &= seen != 0;
        }
    }
    if io.policy().delivery == ControllerDelivery::DriverUapsd {
        io.station(target, None)?;
    }
    if !complete {
        return Err(io::Error::other(
            "inconclusive trial, missing one or more frame classes",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::tests::AP;

    const USB: Mac = [2; 6];

    fn matches_frame(data: &[u8], expected: &[u8]) -> bool {
        observe(data, expected, &mut Changes::default()).is_some()
    }

    fn inputs() -> [Vec<u8>; 2] {
        let peer = Peer::new(AP, USB, ControllerDelivery::HostManaged);
        [
            peer.null.to_vec(),
            peer.encode(AP, false, &crate::gip::packet(4, SYSTEM, 1, &[]))
                .unwrap(),
        ]
    }

    fn capture(frame: &[u8], len: u16, flags: u8) -> Vec<u8> {
        let mut data = vec![0; len.into()];
        data[2..4].copy_from_slice(&len.to_le_bytes());
        data[4] = 2;
        data[8] = flags;
        data.extend_from_slice(&frame[..26]);
        if flags & 0x20 != 0 {
            data.extend([3, 8]);
        }
        data.extend_from_slice(&frame[26..]);
        if flags & 0x10 != 0 {
            data.extend([0; 4]);
        }
        data
    }

    #[test]
    fn possible_header_rewrites_never_complete_a_trial_window() {
        for frame in inputs() {
            let data = capture(&frame, 9, 0x30);
            let mut changes = Changes::default();
            for (pos, mask) in [(22, 16), (23, 1), (24, 8), (24, 0x80), (25, 1)] {
                let mut other = data.clone();
                other[9 + pos] ^= mask;
                let mut only = Changes::default();
                assert_eq!(observe(&other, &frame, &mut only), None);
                assert_eq!(
                    only,
                    Changes {
                        sequence: pos < 24,
                        tid: pos == 24 && mask == 8,
                        other_qos: pos == 25 || mask == 0x80,
                    }
                );
                assert_eq!(observe(&other, &frame, &mut changes), None);
            }
            assert_eq!(
                observe(&data, &frame, &mut changes),
                Some(CaptureRate::Unknown)
            );
            assert!(changes.sequence && changes.tid && changes.other_qos);

            // A fragment, retry, unrelated address or another command with
            // a different sequence number is not evidence of a rewrite.
            let mut ignored = Changes::default();
            let mut unrelated = data.clone();
            unrelated[9 + 23] ^= 1;
            for pos in [1, 4, 10, 16, 22] {
                unrelated[9 + pos] ^= 8;
                assert_eq!(observe(&unrelated, &frame, &mut ignored), None);
                unrelated[9 + pos] ^= 8;
            }
            if frame.len() > 26 {
                unrelated[9 + 28] ^= 1;
                assert_eq!(observe(&unrelated, &frame, &mut ignored), None);
            }
            assert_eq!(ignored, Changes::default());
        }
    }

    #[test]
    fn exact_matches_only_report_explicit_unambiguous_receive_rates() {
        let frame = &inputs()[1];
        let rate = |data: &[u8]| observe(data, frame, &mut Changes::default()).unwrap();
        let mut basic = capture(frame, 10, 0x30);
        basic[4] |= 4;
        basic[9] = 12;
        assert_eq!(rate(&basic), CaptureRate::Basic(12));
        assert_eq!(rate(&basic).to_string(), "6 Mb/s");
        for invalid in [0, 128, 255] {
            basic[9] = invalid;
            assert_eq!(rate(&basic), CaptureRate::Unknown);
        }
        basic[9] = 12;
        for bit in [18, 19, 21, 23, 24] {
            basic[4..8].copy_from_slice(&(6u32 | 1 << bit).to_le_bytes());
            assert_eq!(rate(&basic), CaptureRate::Unknown);
        }

        // Extended bitmap, Flags, Signal, Antenna, pad, RX_FLAGS, MCS,
        // then a per-antenna signal and antenna in a second namespace.
        let mut ht = capture(frame, 23, 0x10);
        ht[4..8].copy_from_slice(&0xa008_4822u32.to_le_bytes());
        ht[8..12].copy_from_slice(&0x820u32.to_le_bytes());
        ht[12..23].copy_from_slice(&[16, 218, 1, 255, 0, 0, 7, 0, 6, 218, 1]);
        assert_eq!(rate(&ht).to_string(), "HT20 MCS 6 long GI");
        ht[19] = 5;
        assert_eq!(rate(&ht).to_string(), "HT40 MCS 6 short GI");
        ht[18] = 2;
        assert_eq!(
            rate(&ht),
            CaptureRate::Ht {
                index: 6,
                bandwidth: None,
                short_gi: None
            }
        );
        ht[18] = 5;
        assert_eq!(rate(&ht), CaptureRate::Unknown);
        ht[18] = 7;
        ht[20] = 77;
        assert_eq!(rate(&ht), CaptureRate::Unknown);
        ht[20] = 6;
        ht[8] |= 4;
        assert_eq!(rate(&ht), CaptureRate::Unknown);
        ht[8] &= !4;
        // Never consume the first byte of the frame as a missing MCS.
        for len in 15..=20 {
            let mut short = ht.clone();
            short.drain(len..23);
            short[2] = len as u8;
            assert_eq!(rate(&short), CaptureRate::Unknown);
        }
    }

    #[test]
    fn require_a_complete_closed_beacon_from_the_test_ap_on_our_channel() {
        let beacon = wire::beacon_frame(AP, 161, false);
        let mut data = capture(&beacon, 9, 0x10);
        assert!(closed_beacon(&data, AP, 161));
        assert!(!closed_beacon(&data, AP, 36));
        assert!(!closed_beacon(&data, USB, 161));
        for n in 0..data.len() {
            assert!(!closed_beacon(&data[..n], AP, 161));
        }
        for (i, mask) in [
            (1, 8),
            (4, 1),
            (10, 1),
            (16, 1),
            (38, 1),
            (46, 1),
            (46, 2),
            (47, 1),
        ] {
            data[9 + i] ^= mask;
            assert!(!closed_beacon(&data, AP, 161));
            data[9 + i] ^= mask;
        }
    }

    #[test]
    fn only_first_matching_qos_submission_counts() {
        for frame in inputs() {
            for flags in [0, 0x10, 0x20, 0x30] {
                let mut data = capture(&frame, 9, flags);
                data[9 + 2] ^= 1;
                assert!(matches_frame(&data, &frame));
                for n in 0..data.len() {
                    // A null with no payload can omit alignment entirely.
                    if flags & 0x20 != 0 && frame.len() == 26 && n + 2 == data.len() {
                        continue;
                    }
                    assert!(!matches_frame(&data[..n], &frame));
                }
                for pos in [0, 1, 4, 10, 16, 22, 24, 25] {
                    data[9 + pos] ^= 8;
                    assert!(!matches_frame(&data, &frame));
                    data[9 + pos] ^= 8;
                }
                data[8] |= 0x40;
                assert!(!matches_frame(&data, &frame));
            }
            let mut local = vec![0, 0, 10, 0, 0, 0x80, 0, 0, 0, 0];
            local.extend(&frame);
            assert!(!matches_frame(&local, &frame));
            let mut changed = capture(&frame, 9, 0);
            *changed.last_mut().unwrap() ^= 1;
            assert!(!matches_frame(&changed, &frame));
            assert!(!matches_frame(&capture(&frame, 9, 0x40), &frame));
        }
    }

    #[test]
    #[ignore = "Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_observer_qos_keeps_waiting_after_near_matches() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd: OwnedFd = rx.into();
        filter(&fd, AP, USB)?;
        let stop = AtomicBool::new(false);
        let mut sequence = 0u16;
        for setup in [true, false] {
            for mut frame in inputs() {
                for _ in 0..LONG_SAMPLES {
                    frame[22..24].copy_from_slice(&sequence.to_le_bytes());
                    sequence += 16;
                    let mut data = capture(&frame, 10, 0x30);
                    data[4] |= 4;
                    data[9] = if setup { 12 } else { 24 };
                    let mut other = data.clone();
                    other[10 + 22] ^= 16;
                    other[10 + 24] ^= 1;
                    tx.send(&other)?;
                    tx.send(&other)?;
                    tx.send(&data)?;
                    let mut changes = Changes::default();
                    let until = Instant::now() + Duration::from_secs(1);
                    let found = observe_until(&fd, &stop, until, |data, _| {
                        observe(data, &frame, &mut changes)
                    })?;
                    assert_eq!(found, Some(CaptureRate::Basic(data[9])));
                    assert!(changes.sequence && changes.tid && !changes.other_qos);
                }
            }
        }
        assert_eq!(sequence >> 4, 400);
        // The trial's stop flag takes precedence over further captures.
        stop.store(true, Ordering::Relaxed);
        let until = Instant::now() + Duration::from_secs(1);
        let stopped = observe_until(&fd, &stop, until, |_, _| Some(()));
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
        Ok(())
    }

    #[test]
    #[ignore = "Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_observer_qos_limits_both_addresses_type_and_length() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd: OwnedFd = rx.into();
        filter(&fd, AP, USB)?;
        let rx = UnixDatagram::from(fd);
        let check = |data: &[u8], accepted| -> io::Result<()> {
            tx.send(data)?;
            let mut buf = [0; 1024];
            let result = rx.recv(&mut buf);
            if accepted {
                assert_eq!(&buf[..result?], data);
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            }
            Ok(())
        };
        for frame in inputs() {
            for len in [9, 512] {
                let mut data = capture(&frame, len, 0x30);
                let offset = usize::from(len);
                check(&data, true)?;
                for (pos, mask) in [
                    (0, 0x80),
                    (1, 8),
                    (1, 0x40),
                    (4, 1),
                    (9, 1),
                    (10, 1),
                    (15, 1),
                    (16, 1),
                    (21, 1),
                ] {
                    data[offset + pos] ^= mask;
                    check(&data, false)?;
                    data[offset + pos] ^= mask;
                }
                check(&data[..offset + 25], false)?;
                data.resize(offset + 37, 0);
                check(&data, false)?;
            }
        }
        Ok(())
    }
}
