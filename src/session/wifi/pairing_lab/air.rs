// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Independent, receive-only measurements for the isolated pairing trial.
//! Never create a second AP or deliver any observed frame to the session.
mod qos;

use super::*;
use nix::libc;
use std::{cell::Cell, sync::mpsc, thread};

fn op(code: u32, k: u32, jt: u8, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

// Only management, ACK, RTS and CTS frames for the trial BSSID or saved pads.
// Truncate in the kernel and never persist addresses or packet bodies.
fn filter(fd: &OwnedFd, mac: Mac, old: Mac, peers: &[Mac]) -> io::Result<()> {
    use libc::{
        BPF_A, BPF_ADD, BPF_ALU, BPF_B, BPF_H, BPF_IND, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD,
        BPF_MISC, BPF_RET, BPF_TXA, BPF_W,
    };
    let drop = op(BPF_RET | BPF_K, 0, 0, 0);
    let mut code = socket::radiotap_filter();
    code.extend([
        op(BPF_LD | BPF_B | BPF_IND, 0, 0, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0xd4, 4, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0xb4, 3, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0xc4, 2, 0),
        op(BPF_JMP | BPF_JSET | BPF_K, 0x0c, 0, 1),
        drop,
    ]);
    let mut accept = |offset, addr: Mac| {
        code.extend([
            op(BPF_LD | BPF_W | BPF_IND, offset, 0, 0),
            op(
                BPF_JMP | BPF_JEQ | BPF_K,
                u32::from_be_bytes(addr[..4].try_into().unwrap()),
                0,
                5,
            ),
            op(BPF_LD | BPF_H | BPF_IND, offset + 4, 0, 0),
            op(
                BPF_JMP | BPF_JEQ | BPF_K,
                u16::from_be_bytes([addr[4], addr[5]]).into(),
                0,
                3,
            ),
            // Limit the frame independently of the driver's metadata.
            // The Xbox beacon is 56 bytes plus an optional four-byte FCS.
            op(BPF_MISC | BPF_TXA, 0, 0, 0),
            op(BPF_ALU | BPF_ADD | BPF_K, 64, 0, 0),
            op(BPF_RET | BPF_A, 0, 0, 0),
        ]);
    };
    accept(4, mac);
    accept(4, old);
    for &peer in peers {
        accept(4, peer);
        accept(10, peer);
    }
    accept(10, mac); // beacons
    code.push(drop);
    if code.len() > 4096 {
        return Err(io::Error::other("too many saved peers for observer"));
    }
    socket::attach_filter(fd, &mut code)
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    Beacon(bool, u8),
    Request,
    Probe,
    Reply(bool),
    Association,
    ReturnToOld,
    Rts,
    Cts,
    AckToPad,
    AckToAp,
    AssocReply,
    ProbeReply,
    Confirm,
}

struct Sample {
    event: Event,
    tsft: Option<u64>,
    rate: Option<u8>,
    signal: Option<i8>,
    sequence: Option<u16>,
    retry: bool,
    duration: u16,
    len: usize,
}

pub(in crate::session::wifi) fn observed(data: &[u8]) -> Option<(frames::Radiotap, &[u8])> {
    let &[0, _, lo, hi] = data.first_chunk()? else {
        return None;
    };
    let (rt, body) = data.split_at_checked(usize::from(u16::from_le_bytes([lo, hi])))?;
    let rt = frames::radiotap(rt).ok()?;
    if rt.tx.is_some() {
        return None; // never trust the observer's own TX status
    }
    let frame = if rt.flags & 16 != 0 {
        body.split_last_chunk::<4>()?.0
    } else {
        body
    };
    Some((rt, frame))
}

fn sample(data: &[u8], mac: Mac, old: Mac, peers: &[Mac]) -> Option<Sample> {
    let (
        frames::Radiotap {
            signal, tsft, rate, ..
        },
        frame,
    ) = observed(data)?;
    let receiver: Mac = frame.get(4..10)?.try_into().ok()?;
    let (event, sequence) = if frame[0] == 0xb4
        && frame.len() == 16
        && frame[10..16] == mac
        && peers.contains(&receiver)
    {
        (Event::Rts, None)
    } else if frame[0] == 0xc4 && frame.len() == 10 && receiver == mac {
        (Event::Cts, None)
    } else if frame[0] == 0xd4 && frame.len() == 10 {
        let ack = if receiver == mac {
            Event::AckToAp
        } else if peers.contains(&receiver) {
            Event::AckToPad
        } else {
            return None;
        };
        (ack, None)
    } else {
        let (hdr, bytes) = frame.split_first_chunk::<24>()?;
        let sender: Mac = hdr[10..16].try_into().ok()?;
        let bssid = &hdr[16..22];
        let from_pad = peers.contains(&sender);
        let event = if sender == mac
            && bssid == mac
            && receiver == [0xff; 6]
            && hdr[0] == 0x80
            && hdr[1] & !8 == 0
            && hdr[22] & 15 == 0
        {
            // Require the complete Xbox vendor element. Unknown pairing
            // flags or a partial element cannot authorize a timing sample.
            let (prefix, fields) = bytes.get(14..32)?.split_at(8);
            if prefix != [221, 16, 0, 0x50, 0xf2, 0x11, 1, 16] {
                return None;
            }
            let &[open @ 0..=1, 0xa5, 0x30, 0x99, channel, ..] = fields else {
                return None;
            };
            Event::Beacon(open == 1, channel)
        } else if from_pad && hdr[0] == 0x40 && (receiver == mac || receiver == [255; 6]) {
            Event::Probe
        } else if old != mac
            && from_pad
            && receiver == old
            && bssid == old
            && matches!(hdr[0], 0 | 0x20)
        {
            Event::ReturnToOld
        } else if from_pad && receiver == mac && bssid == mac {
            match hdr[0] {
                0x70 if bytes.starts_with(&[0x70, 1]) => Event::Request,
                0 | 0x20 => Event::Association,
                _ => return None,
            }
        } else if sender == mac && peers.contains(&receiver) && bssid == mac {
            match hdr[0] {
                0x70 if bytes == wire::ENCRYPT_CONFIRM => Event::Confirm,
                0x70 => Event::Reply(bytes == wire::PAIR_RESPONSE),
                0x10 => Event::AssocReply,
                0x50 => Event::ProbeReply,
                _ => return None,
            }
        } else {
            return None;
        };
        (event, Some(u16::from_le_bytes([hdr[22], hdr[23]]) >> 4))
    };
    Some(Sample {
        event,
        tsft,
        rate,
        signal,
        sequence,
        retry: frame[1] & 8 != 0,
        duration: u16::from_le_bytes([frame[2], frame[3]]),
        len: frame.len(),
    })
}

// An ACK contains only a receiver address. Count it as a possible reply
// ACK only when it is the very next observation, within one millisecond.
// Prefer radio timestamps when both exist. USB can batch host reads.
#[derive(Clone, Copy)]
struct Stamp {
    host: Duration,
    tsft: Option<u64>,
}

impl Stamp {
    fn follows(self, reply: Self) -> bool {
        match (self.tsft, reply.tsft) {
            (Some(end), Some(start)) => end.checked_sub(start).is_some_and(|us| us <= 1000),
            _ => self
                .host
                .checked_sub(reply.host)
                .is_some_and(|d| d <= Duration::from_millis(1)),
        }
    }
}

pub(super) struct Observer {
    fd: OwnedFd,
    plan: Plan,
    mac: Mac,
    old: Mac,
    peers: Vec<Mac>,
    pub(super) start: Instant,
    beacon: Option<bool>,
    frames: u32,
    requests: u32,
    replies: u32,
    acks: u32,
    pending: Option<Stamp>,
}

impl Observer {
    pub(super) fn open(
        plan: Plan,
        channel: u8,
        mac: Mac,
        old: Mac,
        original: &Bonds,
    ) -> io::Result<Self> {
        let peers: Vec<_> = original.paired().keys().copied().collect();
        let monitor = plan.passive_monitor(channel)?;
        let fd = socket::Socket::filtered_fd(monitor, |fd| filter(fd, mac, old, &peers))?;
        println!("Passive observer on channel {channel}. Listening for the test beacon.");
        Ok(Self {
            fd,
            plan,
            mac,
            old,
            peers,
            start: Instant::now(),
            beacon: None,
            frames: 0,
            requests: 0,
            replies: 0,
            acks: 0,
            pending: None,
        })
    }

    fn read(&mut self) -> io::Result<()> {
        let mut data = [0; 4096];
        let Some(n) = socket::Socket::read_fd(&self.fd, &mut data, Duration::from_millis(30))?
        else {
            return Ok(());
        };
        let pending = self.pending.take();
        let Some(s) = sample(&data[..n], self.mac, self.old, &self.peers) else {
            return Ok(());
        };
        let elapsed = self.start.elapsed();
        let stamp = Stamp {
            host: elapsed,
            tsft: s.tsft,
        };
        let event = match s.event {
            Event::Beacon(open, _) => {
                if self.beacon.replace(open) == Some(open) {
                    return Ok(());
                }
                if open {
                    "pairing beacon"
                } else {
                    "closed beacon"
                }
            }
            Event::Probe => "probe from saved controller",
            Event::Request => {
                self.requests += 1;
                "pairing request"
            }
            Event::Reply(true) => {
                self.replies += 1;
                self.pending = Some(stamp);
                if s.retry && self.replies > 2 {
                    return Ok(());
                }
                "pairing reply (payload matches)"
            }
            Event::Reply(false) => "unexpected pairing payload",
            Event::Association if self.old == self.mac => "association to original address",
            Event::Association => "association to NEW address",
            Event::ReturnToOld => "association to OLD address",
            Event::Rts => "RTS from AP",
            Event::Cts => return Ok(()),
            Event::AckToAp if pending.is_some_and(|reply| stamp.follows(reply)) => {
                self.acks += 1;
                "ACK to AP after pairing reply"
            }
            Event::AckToAp => return Ok(()),
            Event::AckToPad if self.replies == 0 => "ACK to controller",
            Event::AckToPad => return Ok(()),
            Event::AssocReply => "association reply",
            Event::ProbeReply => "probe reply",
            Event::Confirm => "encryption reply",
        };
        self.frames += 1;
        if self.frames <= 128 {
            let rate = s.rate.map_or_else(
                || "unknown".to_owned(),
                |r| format!("{} Mb/s", f32::from(r) / 2.0),
            );
            println!(
                "Air +{} µs · {event} · TSFT {:?} · {rate} · {:?} dBm · seq {:?} · retry {} · duration {} · {} bytes",
                elapsed.as_micros(),
                s.tsft,
                s.signal,
                s.sequence,
                s.retry,
                s.duration,
                s.len
            );
        }
        Ok(())
    }

    pub(super) fn record(mut self, run: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(4);
        while self.beacon.is_none() {
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "Radio observer did not hear the Xbox beacon. Pairing stayed closed",
                ));
            }
            self.read()?;
        }
        let result = thread::scope(|scope| {
            let (done, rx) = mpsc::channel::<()>();
            let reader = scope.spawn(|| -> io::Result<()> {
                let rx = rx;
                while matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                    self.read()?;
                }
                Ok(())
            });
            let result = run();
            drop(done);
            reader.join().unwrap().and(result)
        });
        println!(
            "Radio observations · pairing requests {} · matching replies {} · possible ACKs within 1 ms of a reply {}. Missing frames are inconclusive.",
            self.requests, self.replies, self.acks
        );
        let phy = self.plan.phy;
        drop(self);
        roam::wait_for_removal(phy)?;
        result
    }
}

fn observe_until<T>(
    fd: &OwnedFd,
    stop: &AtomicBool,
    deadline: Instant,
    mut inspect: impl FnMut(&[u8], Instant) -> Option<T>,
) -> io::Result<Option<T>> {
    let mut data = [0; 4096];
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_millis(1), Duration::from_millis(10));
        if let Some(n) = socket::Socket::read_fd(fd, &mut data, timeout)? {
            let now = Instant::now();
            if now <= deadline
                && let Some(found) = inspect(&data[..n], now)
            {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

pub(super) enum Trial {
    Management,
    Qos { long: bool },
}

// Compare first transmissions to our own idle USB monitor. No controller
// addresses, no pairing window, no admission, and at most one submission
// per beacon. Keep measurements separate from all real pairing evidence.
pub(super) fn timing(
    plan: Plan,
    passive: Plan,
    name: &str,
    stop: &AtomicBool,
    trial: Trial,
) -> io::Result<()> {
    let channel = plan.scan[0];
    let mac = plan.mac;
    let phy = plan.phy;
    let monitor = passive.passive_monitor(channel)?;
    let target = passive.observer_address(monitor)?;
    if target == mac {
        return Err(io::Error::other("test radios have identical addresses"));
    }
    let result = match trial {
        Trial::Management => management(plan, monitor, target, name, stop),
        Trial::Qos { long } => {
            let result = qos::measure(plan, &passive, monitor, target, stop, long);
            roam::wait_for_removal(phy).and(result)
        }
    };
    let usb_phy = passive.phy;
    drop(passive);
    roam::wait_for_removal(usb_phy)?;
    result
}

fn management(
    plan: Plan,
    monitor: u32,
    target: Mac,
    name: &str,
    stop: &AtomicBool,
) -> io::Result<()> {
    let channel = plan.scan[0];
    let mac = plan.mac;
    let phy = plan.phy;
    let mut alias = [0; 6];
    openssl::rand::rand_bytes(&mut alias)?;
    alias[0] = (alias[0] & !1) | 2;
    if alias == mac || alias == target {
        return Err(io::Error::other("test address conflict"));
    }
    let _reserved = control_socket::reserve(alias)?;
    let fd = socket::Socket::filtered_fd(monitor, |fd| filter(fd, mac, mac, &[target, alias]))?;
    let rts = Cell::new(0u32);
    let cts = Cell::new(0u32);
    let next = |peer, expect, deadline: Instant| -> io::Result<Option<Instant>> {
        observe_until(&fd, stop, deadline, |data, now| {
            let s = sample(data, mac, mac, &[peer])?;
            match s.event {
                Event::Rts => rts.set(rts.get() + 1),
                Event::Cts => cts.set(cts.get() + 1),
                e if e == expect && !s.retry => return Some(now),
                _ => {}
            }
            None
        })
    };
    let compare = |plan: Plan| -> io::Result<()> {
        let role = if plan.is_go() { "P2P-GO" } else { "AP" };
        if plan.setup.pairing[pairing::band(channel)] != pairing::Support::Station {
            return Err(io::Error::other(
                "card lacks temporary station support on this channel",
            ));
        }
        let io = socket::Socket::bind(plan.start()?, mac)?;
        let deadline = Instant::now() + Duration::from_secs(18);
        println!(
            "Closed {role} on channel {channel}. USB can acknowledge its address. The reserved address has no receiver."
        );
        let sample_set = |kind: &str, peer: Mac| -> io::Result<()> {
            let label = if peer == target { "USB" } else { "unanswered" };
            let frame = wire::frame(0x70, mac, peer, &wire::PAIR_RESPONSE);
            for _ in 0..3 {
                next(peer, Event::Beacon(false, channel), deadline)?
                    .ok_or_else(|| io::Error::other("missing closed beacon"))?;
                io.interfaces.check()?;
                thread::sleep(Duration::from_millis(3));
                rts.set(0);
                cts.set(0);
                let start = Instant::now();
                io.management(&frame)?;
                let submitted = start.elapsed().as_micros();
                let observed = next(peer, Event::Reply(true), start + Duration::from_millis(60))?
                    .map(|v| v.duration_since(start).as_micros());
                let mut ack = None;
                let mut data = [0; 4096];
                let end = Instant::now() + Duration::from_millis(25);
                while Instant::now() < end {
                    if let Some(n) = io.read(&mut data, Duration::from_millis(3))?
                        && let Ok(Incoming {
                            peer: dst,
                            kind: Kind::Sent(Reply::Pairing(_), ok),
                            ..
                        }) = frames::parse(&mut data[..n], mac, io.policy().monitor)
                        && dst == peer
                    {
                        ack = Some(ok);
                        break;
                    }
                }
                println!(
                    "{role} · {kind} · {label} · submitted {submitted} µs · observed {observed:?} µs · ACK {ack:?} · RTS {} · CTS {}",
                    rts.get(),
                    cts.get()
                );
            }
            Ok(())
        };
        sample_set("baseline", target)?;
        sample_set("baseline", alias)?;
        let prepare = |peer| -> io::Result<()> {
            let start = Instant::now();
            io.interfaces.station(peer, Some(1))?;
            println!(
                "{role} · station added in {} µs",
                start.elapsed().as_micros()
            );
            Ok(())
        };
        prepare(alias)?;
        sample_set("unrelated", target)?;
        sample_set("prepared", alias)?;
        io.interfaces.station(alias, None)?;
        sample_set("removed", target)?;
        prepare(target)?;
        sample_set("prepared", target)?;
        io.interfaces.station(target, None)
    };
    let go = plan.is_go();
    let result = compare(plan);
    roam::wait_for_removal(phy)?;
    result?;
    if go {
        let mut ap = Plan::inspect(name, Mode::Share, true)?;
        if ap.phy != phy || ap.scan[0] != channel {
            return Err(io::Error::other("sharing channel changed"));
        }
        ap.use_saved(mac)?;
        if let Err(e) = ap.conventional_ap() {
            println!("Skipping conventional AP comparison ({e}).");
            return Ok(());
        }
        let result = compare(ap);
        roam::wait_for_removal(phy)?;
        result?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::tests::AP;
    const PAD: Mac = [2; 6];
    const OLD: Mac = [4; 6];

    fn packet(src: Mac, dest: Mac, bssid: Mac, kind: u16, body: &[u8]) -> Vec<u8> {
        let mut data = vec![0, 0, 19, 0, 39, 0, 0, 0];
        data.extend(43210u64.to_le_bytes());
        data.extend([16, 12, 200]);
        let mut mpdu = wire::frame(kind, src, dest, body);
        mpdu[16..22].copy_from_slice(&bssid);
        match kind {
            0xd4 | 0xc4 => mpdu.truncate(10),
            0xb4 => mpdu.truncate(16),
            _ => (),
        }
        data.extend(mpdu);
        data.extend([0; 4]);
        data
    }

    #[test]
    fn only_a_nearby_ack_can_follow_a_reply() {
        let stamp = |us, tsft| Stamp {
            host: Duration::from_micros(us),
            tsft,
        };
        let reply = stamp(100, Some(500));
        assert!(stamp(5000, Some(561)).follows(reply));
        assert!(!stamp(101, Some(1501)).follows(reply));
        assert!(!stamp(101, Some(499)).follows(reply));
        assert!(stamp(200, None).follows(reply));
        assert!(!stamp(1101, None).follows(reply));
    }

    #[test]
    fn independent_measurement_excludes_local_status_and_unrelated_traffic() {
        let reply = packet(AP, PAD, AP, 0x0870, &wire::PAIR_RESPONSE);
        let s = sample(&reply, AP, OLD, &[PAD]).unwrap();
        assert_eq!(s.tsft, Some(43210));
        assert_eq!(s.rate, Some(12));
        assert_eq!(s.signal, Some(-56));
        assert_eq!(s.event, Event::Reply(true));
        assert!(s.retry);
        assert_eq!(s.len, 35);
        let mut tx = reply.clone();
        tx[5] |= 128;
        assert!(sample(&tx, AP, OLD, &[PAD]).is_none());
        assert!(sample(&reply, AP, OLD, &[[6; 6]]).is_none());
        let association = packet(PAD, AP, AP, 0, &[0; 14]);
        assert_eq!(
            sample(&association, AP, AP, &[PAD]).unwrap().event,
            Event::Association
        );
        let mut truncated = reply.clone();
        truncated[7] |= 128;
        truncated[2] = 8;
        assert!(sample(&truncated, AP, OLD, &[PAD]).is_none());
        let beacon = wire::beacon_frame(AP, 161, true);
        for (src, dst, bss, kind, body, expected) in [
            (PAD, [255; 6], [255; 6], 0x40, &[][..], Event::Probe),
            (PAD, AP, AP, 0x70, &[0x70, 1, 1][..], Event::Request),
            (AP, PAD, AP, 0x70, &[0; 11], Event::Reply(false)),
            (PAD, OLD, OLD, 0, &[0; 14], Event::ReturnToOld),
            (PAD, AP, AP, 0, &[0; 14], Event::Association),
            (
                AP,
                [255; 6],
                AP,
                0x80,
                &beacon[24..],
                Event::Beacon(true, 161),
            ),
            (AP, PAD, AP, 0xb4, &[], Event::Rts),
            (PAD, AP, AP, 0xc4, &[], Event::Cts),
            (AP, PAD, AP, 0xd4, &[], Event::AckToPad),
            (PAD, AP, AP, 0xd4, &[], Event::AckToAp),
        ] {
            let bytes = packet(src, dst, bss, kind, body);
            assert_eq!(sample(&bytes, AP, OLD, &[PAD]).unwrap().event, expected);
            for n in 0..bytes.len() {
                let _ = sample(&bytes[..n], AP, OLD, &[PAD]);
            }
        }
    }

    #[test]
    #[ignore = "Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_observer_excludes_data_and_other_networks() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd: OwnedFd = rx.into();
        filter(&fd, AP, OLD, &[PAD])?;
        let rx = UnixDatagram::from(fd);
        for (src, dst, kind, expected) in [
            (PAD, AP, 0x70, true),
            (PAD, [255; 6], 0x40, true),
            (AP, PAD, 0x70, true),
            (PAD, OLD, 0, true),
            (AP, PAD, 0xd4, true),
            (AP, PAD, 0xb4, true),
            (PAD, AP, 0xc4, true),
            (PAD, [8; 6], 0xc4, false),
            (PAD, AP, 0xd4, true),
            (AP, [255; 6], 0x80, true),
            (AP, PAD, 0x4288, false),
            ([6; 6], [8; 6], 0x70, false),
            ([6; 6], [255; 6], 0x80, false),
        ] {
            for len in [19u16, 512] {
                let mut body = [0; 150];
                body[..2].copy_from_slice(&[0x70, 1]);
                let beacon = wire::beacon_frame(AP, 161, true);
                let payload = if kind == 0x80 { &beacon[24..] } else { &body };
                let bssid = if dst == OLD { OLD } else { AP };
                let mut data = packet(src, dst, bssid, kind, payload);
                data.splice(19..19, vec![0; usize::from(len) - 19]);
                data[2..4].copy_from_slice(&len.to_le_bytes());
                tx.send(&data)?;
                let mut bytes = [0; 1024];
                let n = rx.recv(&mut bytes);
                if expected {
                    let n = n?;
                    assert_eq!(n, data.len().min(usize::from(len) + 64));
                    assert_eq!(&bytes[..n], &data[..n]);
                    assert!(sample(&bytes[..n], AP, OLD, &[PAD]).is_some());
                } else {
                    assert_eq!(n.unwrap_err().kind(), io::ErrorKind::WouldBlock);
                }
            }
        }
        Ok(())
    }
}
