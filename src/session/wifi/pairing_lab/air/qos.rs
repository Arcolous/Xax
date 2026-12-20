//! Closed-beacon trial of the normal monitor injection path. The only
//! destination is our independent USB radio. No station or key is installed.
use super::*;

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

fn matches_frame(data: &[u8], expected: &[u8]) -> bool {
    let Some((rt, frame)) = observed(data) else {
        return false;
    };
    let (Some((hdr, body)), Some((sent, payload))) = (
        frame.split_first_chunk::<26>(),
        expected.split_first_chunk::<26>(),
    ) else {
        return false;
    };
    // Firmware may update Duration. Require the exact sequence, QoS control,
    // flags and payload, excluding only declared capture padding and FCS.
    let body = if rt.flags & 0x20 != 0 && !body.is_empty() {
        body.get(2..)
    } else {
        Some(body)
    };
    hdr[..2] == sent[..2] && hdr[4..] == sent[4..] && body == Some(payload)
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
) -> io::Result<()> {
    let mac = plan.mac;
    let channel = plan.scan[0];
    let beacons = socket::Socket::filtered_fd(monitor, |fd| super::filter(fd, mac, mac, &[]))?;
    let rx = socket::Socket::filtered_fd(monitor, |fd| filter(fd, mac, target))?;
    let io = socket::Socket::bind(plan.start()?, mac)?;
    let mut peer = Peer::new(mac, target);
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut complete = true;
    for setup in [true, false] {
        peer.setup = setup;
        let mode = if setup { "setup" } else { "play" };
        for command in [false, true] {
            let kind = if command { "Identify" } else { "empty" };
            let mut seen = 0;
            for id in 1..=3 {
                let mut frame = if command {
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
                peer.transmit(&io, &mut frame)?;
                let submitted = start.elapsed().as_micros();
                let observed =
                    observe_until(&rx, stop, start + Duration::from_millis(60), |data, now| {
                        matches_frame(data, &frame).then_some(now.duration_since(start).as_micros())
                    })?;
                seen += usize::from(observed.is_some());
                println!("{mode} {kind} · submitted {submitted} µs · USB observed {observed:?} µs");
            }
            println!("{mode} {kind} · {seen}/3 observed");
            complete &= seen != 0;
        }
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

    fn inputs() -> [Vec<u8>; 2] {
        let peer = Peer::new(AP, USB);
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
