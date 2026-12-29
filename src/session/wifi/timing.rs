// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Live queue timing and opt-in delivery diagnostics. No observations
//! influence controller deadlines, delivery decisions or retransmissions.
use super::{Mac, Rejection, Reply, feedback, frames};
use nix::{
    errno::Errno,
    libc,
    sys::socket::{self, ControlMessageOwned, MsgFlags},
};
use std::{
    collections::VecDeque,
    io::{self, IoSliceMut},
    os::fd::{AsRawFd, OwnedFd},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const WINDOW: usize = 1024;
const IN_FLIGHT: usize = 32;

// A receiver can associate repeatedly during one run. Count only the
// interval from the first submitted encryption reply to the end of setup.
// A successful CCMP check alone does not imply a fresh packet.
#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(super) struct ProtectedSetup {
    #[serde(skip)]
    pub polls_before: u32,
    pub polls: u32,
    pub repeated_polls: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub deferred_poll: bool,
    pub queued: usize,
    pub first_ack: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub padded_failure: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_rejection: Option<super::ccmp::OpenError>,
    pub submitted: u64,
    pub rejected: u64,
    pub identify: u64,
    pub metadata_acks: u64,
    pub authenticated: u64,
    pub fresh: u64,
    pub invalid: u64,
    pub zero_packet_numbers: u64,
    pub verification_failures: u64,
    pub clear: u64,
}

impl ProtectedSetup {
    pub fn receive(count: &mut u64, kind: super::diagnose::SetupRx, signal_dbm: Option<i8>) {
        if *count == 0 {
            super::mark(super::Evidence::FirstRx { kind, signal_dbm });
        }
        *count += 1;
    }
}

pub(super) struct Samples(VecDeque<Duration>);

impl Samples {
    pub(super) fn new() -> Self {
        Self(VecDeque::with_capacity(WINDOW))
    }

    pub(super) fn push(&mut self, delay: Duration) {
        if self.0.len() == WINDOW {
            self.0.pop_front();
        }
        self.0.push_back(delay);
    }

    // Only sort after the input loop has stopped.
    pub(super) fn summary(&mut self) -> String {
        let v = self.0.make_contiguous();
        if v.is_empty() {
            return "no samples".into();
        }
        v.sort_unstable();
        let percentile = |p: usize| v[(v.len() * p).div_ceil(100) - 1].as_micros();
        format!(
            "{} samples · p50 {} µs · p95 {} µs · p99 {} µs · max {} µs",
            v.len(),
            percentile(50),
            percentile(95),
            percentile(99),
            percentile(100)
        )
    }
}

// Keep the monitor retry separate from cookie-bearing AP submissions.
// The small fixed set lets us reserve every sample window before play.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tx {
    Pairing,
    Encryption,
    Association,
    Other,
    Retry,
    SetupCommand,
    PlayCommand,
    SetupNull,
    PlayNull,
}

impl Tx {
    const ALL: [(Self, &'static str); 9] = [
        (Self::Pairing, "AP pairing"),
        (Self::Encryption, "AP encryption"),
        (Self::Association, "AP association"),
        (Self::Other, "other management"),
        (Self::Retry, "monitor pairing retry"),
        (Self::SetupCommand, "setup command"),
        (Self::PlayCommand, "play command"),
        (Self::SetupNull, "setup null"),
        (Self::PlayNull, "play null"),
    ];

    fn monitor(frame: &[u8], setup: bool) -> Self {
        match (frame.first(), setup) {
            (Some(0x70), _) => Self::Retry,
            (Some(0xc8), true) => Self::SetupNull,
            (Some(0xc8), false) => Self::PlayNull,
            (_, true) => Self::SetupCommand,
            (_, false) => Self::PlayCommand,
        }
    }

    fn management(reply: Reply) -> Self {
        match reply {
            Reply::Pairing(_) => Self::Pairing,
            Reply::Encryption | Reply::PaddedEncryptionFailure => Self::Encryption,
            Reply::Association | Reply::Reassociation => Self::Association,
            Reply::Metadata { .. } | Reply::Playback { .. } => Self::Other,
        }
    }
}

struct Flow {
    accepted: u64,
    rejected: u64,
    uncertain: u64,
    submission: Samples,
    failure: Samples,
}

impl Flow {
    fn new() -> Self {
        Self {
            accepted: 0,
            rejected: 0,
            uncertain: 0,
            submission: Samples::new(),
            failure: Samples::new(),
        }
    }
}

struct Delivery {
    tracked: u64,
    acknowledged: u64,
    negative: u64,
    ack: Samples,
    no_ack: Samples,
}

impl Delivery {
    fn new() -> Self {
        Self {
            tracked: 0,
            acknowledged: 0,
            negative: 0,
            ack: Samples::new(),
            no_ack: Samples::new(),
        }
    }

    fn missing(&self) -> u64 {
        self.tracked - self.acknowledged - self.negative
    }
}

pub(super) struct Timing {
    mac: Mac,
    read: Option<Instant>,
    pending: VecDeque<(u64, Mac, Tx, Instant)>,
    queue: Samples,
    reads: u64,
    rejections: [u64; Rejection::ALL.len()],
    flows: [Flow; Tx::ALL.len()],
    pairing: Delivery,
    encryption: Delivery,
    malformed: u64,
    read_errors: u64,
    unmatched: u64,
    evicted: u64,
    truncated: u64,
}

impl Timing {
    pub(super) fn transmit_labels() -> impl Iterator<Item = &'static str> {
        Tx::ALL.into_iter().map(|(_, label)| label)
    }

    pub(super) fn new(mac: Mac) -> Self {
        Self {
            mac,
            read: None,
            pending: VecDeque::with_capacity(IN_FLIGHT),
            queue: Samples::new(),
            reads: 0,
            rejections: [0; Rejection::ALL.len()],
            flows: std::array::from_fn(|_| Flow::new()),
            pairing: Delivery::new(),
            encryption: Delivery::new(),
            malformed: 0,
            read_errors: 0,
            unmatched: 0,
            evicted: 0,
            truncated: 0,
        }
    }
}

// One ancillary buffer per monitor. Only the peak is needed for live status.
// The optional recorder retains samples for its offline percentile report.
pub(super) struct ReceiveClock {
    control: Vec<u8>,
    pub max_queue_us: Option<u64>,
}

impl ReceiveClock {
    pub fn start(fd: &OwnedFd) -> Self {
        if let Err(e) = socket::setsockopt(fd, socket::sockopt::ReceiveTimestampns, &true) {
            eprintln!("Monitor receive timestamps unavailable ({e})");
        }
        Self {
            control: nix::cmsg_space!(libc::timespec),
            max_queue_us: None,
        }
    }

    pub fn receive(
        &mut self,
        fd: &OwnedFd,
        buf: &mut [u8],
        mut timing: Option<&mut Timing>,
    ) -> nix::Result<usize> {
        if let Some(t) = timing.as_deref_mut() {
            t.read = None;
        }
        let limit = buf.len();
        let mut iov = [IoSliceMut::new(buf)];
        let msg = socket::recvmsg::<()>(
            fd.as_raw_fd(),
            &mut iov,
            Some(&mut self.control),
            MsgFlags::MSG_TRUNC,
        )?;
        if msg.bytes > limit {
            if let Some(t) = timing {
                t.truncated += 1;
            }
        } else if msg.bytes > 0 {
            if let Some(t) = timing.as_deref_mut() {
                t.reads += 1;
                t.read = Some(Instant::now());
            }
            // SCM_TIMESTAMPNS uses the wall clock. Compare only to a wall
            // clock reading from this receive, and skip missing/future stamps.
            if let Ok(mut cmsgs) = msg.cmsgs()
                && let Some(stamp) = cmsgs.find_map(|c| match c {
                    ControlMessageOwned::ScmTimestampns(ts) => Some(ts),
                    _ => None,
                })
                && let Ok(seconds) = u64::try_from(stamp.tv_sec())
                && (0..1_000_000_000).contains(&stamp.tv_nsec())
                && let Ok(elapsed) = SystemTime::now().duration_since(UNIX_EPOCH)
                && let Some(delay) =
                    elapsed.checked_sub(Duration::new(seconds, stamp.tv_nsec() as u32))
            {
                self.max_queue_us = self.max_queue_us.max(Some(delay.as_micros() as u64));
                if let Some(t) = timing {
                    t.queue.push(delay);
                }
            }
        }
        Ok(msg.bytes)
    }
}

impl Timing {
    pub fn finish_input(&mut self) {
        self.read = None;
    }

    pub fn rejected(&mut self, reason: Rejection) {
        // Rejection ends this dispatch. A read can contribute at most
        // one reason and cannot time a later unrelated submission.
        if self.read.take().is_some() {
            self.rejections[reason as usize] += 1;
        }
    }

    fn record(&mut self, kind: Tx, error: Option<&io::Error>, now: Instant) {
        let flow = &mut self.flows[kind as usize];
        if let Some(e) = error {
            // A missing or malformed submission cookie is inconclusive.
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::InvalidData
            ) {
                flow.uncertain += 1;
            } else {
                flow.rejected += 1;
            }
            if let Some(read) = self.read {
                flow.failure.push(now.duration_since(read));
            }
        } else {
            flow.accepted += 1;
            if let Some(read) = self.read.take() {
                flow.submission.push(now.duration_since(read));
            }
        }
    }

    pub fn monitor(&mut self, frame: &[u8], setup: bool, result: &io::Result<()>, now: Instant) {
        self.record(Tx::monitor(frame, setup), result.as_ref().err(), now);
    }

    pub fn management(&mut self, frame: &[u8], result: &io::Result<u64>, now: Instant) {
        let reply = frames::tx_reply(frame, self.mac, false);
        let kind = reply.map_or(Tx::Other, |(_, reply)| Tx::management(reply));
        self.record(kind, result.as_ref().err(), now);
        if let (Ok(cookie), Some((peer, _))) = (result, reply) {
            match kind {
                Tx::Pairing => self.pairing.tracked += 1,
                Tx::Encryption => self.encryption.tracked += 1,
                _ => return,
            }
            if self.pending.len() == IN_FLIGHT {
                self.pending.pop_front();
                self.evicted += 1;
            }
            self.pending.push_back((*cookie, peer, kind, now));
        }
    }

    pub fn status(&mut self, result: &io::Result<Option<feedback::Report>>, now: Instant) {
        let report = match result {
            Ok(Some(report)) => report,
            Ok(None) => return,
            Err(e) => {
                if e.kind() == io::ErrorKind::InvalidData {
                    self.malformed += 1;
                } else {
                    self.read_errors += 1;
                }
                return;
            }
        };
        // The AP can assign a different sequence. Match once by cookie,
        // peer and reply type, independently of the protocol retry logic.
        let kind = Tx::management(report.reply);
        let Some(i) = self.pending.iter().position(|&(cookie, peer, sent, _)| {
            cookie == report.cookie && peer == report.peer && sent == kind
        }) else {
            self.unmatched += 1;
            return;
        };
        let (_, _, _, sent) = self.pending.remove(i).unwrap();
        let delivery = match kind {
            Tx::Pairing => &mut self.pairing,
            Tx::Encryption => &mut self.encryption,
            _ => return,
        };
        let samples = if report.acked {
            delivery.acknowledged += 1;
            &mut delivery.ack
        } else {
            delivery.negative += 1;
            &mut delivery.no_ack
        };
        samples.push(now.duration_since(sent));
    }

    // Consume PACKET_STATISTICS only once, after the guided trial stops.
    pub(super) fn snapshot(&mut self, fd: &OwnedFd, listening: bool) -> serde_json::Value {
        use serde_json::{Value, json};
        fn samples(s: &mut Samples) -> Value {
            let v = s.0.make_contiguous();
            if v.is_empty() {
                return Value::Null;
            }
            v.sort_unstable();
            let p = |n: usize| v[(v.len() * n).div_ceil(100) - 1].as_micros();
            json!({"samples":v.len(),"p50":p(50),"p95":p(95),"p99":p(99),"max":p(100)})
        }
        let mut tx = json!({});
        for (kind, name) in Tx::ALL {
            let flow = &mut self.flows[kind as usize];
            tx[name] = json!({"accepted":flow.accepted,"rejected":flow.rejected,"unconfirmed":flow.uncertain,
                "read_to_send_us":samples(&mut flow.submission),"read_to_error_us":samples(&mut flow.failure)});
        }
        let mut rejected = json!({});
        for (reason, name) in Rejection::ALL {
            rejected[name] = json!(self.rejections[reason as usize]);
        }
        let status = |d: &mut Delivery| {
            json!({"positive":d.acknowledged,"negative":d.negative,"missing":d.missing(),
            "ack_us":samples(&mut d.ack),"negative_us":samples(&mut d.no_ack)})
        };
        let packets = packet_stats(fd).ok();
        json!({"packets":packets.as_ref().map(|s|s.tp_packets),"socket_drops":packets.map(|s|s.tp_drops),
            "reads":self.reads,"rejected":rejected,"truncated":self.truncated,"tx":tx,"read_delay_us":samples(&mut self.queue),
            "nl80211":{"listening":listening,"pairing":status(&mut self.pairing),"encryption":status(&mut self.encryption),
            "malformed":self.malformed,"read_errors":self.read_errors,"unmatched":self.unmatched,"evicted":self.evicted}})
    }

    pub fn report(&mut self, fd: &OwnedFd, listening: bool) {
        eprintln!(
            "Wi-Fi RX · {} complete monitor reads · {} classified rejections",
            self.reads,
            self.rejections.iter().sum::<u64>()
        );
        for (reason, label) in Rejection::ALL {
            let count = self.rejections[reason as usize];
            if count != 0 {
                eprintln!("Wi-Fi RX · {label} · {count}");
            }
        }
        eprintln!(
            "Wi-Fi timing · monitor timestamp to read · {} · {} truncated",
            self.queue.summary(),
            self.truncated
        );
        for (kind, label) in Tx::ALL {
            let flow = &mut self.flows[kind as usize];
            if flow.accepted + flow.rejected + flow.uncertain == 0 {
                continue;
            }
            eprintln!(
                "Wi-Fi TX · {label} submissions · {} accepted · {} rejected · {} unconfirmed · read to first submission · {}",
                flow.accepted,
                flow.rejected,
                flow.uncertain,
                flow.submission.summary()
            );
            if !flow.failure.0.is_empty() {
                eprintln!(
                    "Wi-Fi TX · {label} · read to submission error · {}",
                    flow.failure.summary()
                );
            }
        }
        if listening {
            for (label, delivery) in [
                ("pairing", &mut self.pairing),
                ("encryption", &mut self.encryption),
            ] {
                if delivery.tracked > 0 {
                    eprintln!(
                        "Wi-Fi nl80211 · {label} · {} positive reports · {} negative reports · {} without matched status",
                        delivery.acknowledged,
                        delivery.negative,
                        delivery.missing()
                    );
                    eprintln!(
                        "Wi-Fi nl80211 · {label} submission to positive report · {} · to negative report · {}",
                        delivery.ack.summary(),
                        delivery.no_ack.summary()
                    );
                }
            }
            eprintln!(
                "Wi-Fi nl80211 · {} malformed · {} read errors · {} unmatched reports · {} evicted submissions",
                self.malformed, self.read_errors, self.unmatched, self.evicted
            );
        } else {
            eprintln!("Wi-Fi nl80211 · management feedback unavailable");
        }
        match packet_stats(fd) {
            Ok(s) => eprintln!(
                "Wi-Fi monitor · {} packets · {} socket drops",
                s.tp_packets, s.tp_drops
            ),
            Err(e) => eprintln!("Monitor socket counts unavailable ({e})"),
        }
    }
}

// PACKET_STATISTICS resets these socket-local counters. Read once at shutdown.
pub(super) fn packet_stats(fd: &OwnedFd) -> io::Result<libc::tpacket_stats> {
    let mut stats = libc::tpacket_stats {
        tp_packets: 0,
        tp_drops: 0,
    };
    let mut len = size_of_val(&stats) as libc::socklen_t;
    // SAFETY: the non-ring packet socket uses tpacket_stats. Both pointers
    // are writable for the full length of this getsockopt call.
    Errno::result(unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_PACKET,
            libc::PACKET_STATISTICS,
            std::ptr::from_mut(&mut stats).cast(),
            &mut len,
        )
    })?;
    if len as usize != size_of_val(&stats) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{self, tests::AP};
    use std::os::unix::net::UnixDatagram;

    const PAD: Mac = [2; 6];

    #[test]
    fn rx_counts_are_per_reason_and_limited_to_active_dispatch() {
        let mut timing = Timing::new(AP);
        for (i, (reason, _)) in Rejection::ALL.into_iter().enumerate() {
            for _ in 0..=i {
                timing.read = Some(Instant::now());
                timing.rejected(reason);
                timing.rejected(reason);
                timing.monitor(&[0x88], false, &Ok(()), Instant::now());
                timing.finish_input();
            }
            timing.rejected(reason);
            assert_eq!(timing.rejections[reason as usize], i as u64 + 1);
        }
        assert!(timing.rejections.iter().all(|n| *n > 0));
        assert!(
            timing.flows[Tx::PlayCommand as usize]
                .submission
                .0
                .is_empty()
        );
    }

    #[test]
    fn sample_window_retains_the_latest_delays_and_uses_nearest_ranks() {
        let mut samples = Samples::new();
        assert_eq!(samples.summary(), "no samples");
        for us in (1..=WINDOW + 100).rev() {
            samples.push(Duration::from_micros(us as u64));
        }
        assert_eq!(
            samples.summary(),
            "1024 samples · p50 512 µs · p95 973 µs · p99 1014 µs · max 1024 µs"
        );
    }

    #[test]
    fn only_first_success_during_dispatch_counts_as_submission_latency() {
        let mut timing = Timing::new(AP);
        let then = Instant::now();
        timing.read = Some(then);
        timing.monitor(&[0x88], false, &Ok(()), then + Duration::from_micros(17));
        timing.monitor(&[0x88], false, &Ok(()), then + Duration::from_micros(29));
        timing.read = Some(then);
        timing.finish_input();
        timing.monitor(&[0x88], false, &Ok(()), then + Duration::from_micros(41));
        assert_eq!(
            timing.flows[Tx::PlayCommand as usize].submission.0,
            [Duration::from_micros(17)]
        );
    }

    #[test]
    fn submission_errors_and_unconfirmed_cookies_never_imply_delivery() {
        let mut timing = Timing::new(AP);
        let start = Instant::now();
        let at = |us| start + Duration::from_micros(us);
        let busy = || io::Error::from_raw_os_error(libc::ENOBUFS);
        let pairing = wire::frame(0x70, AP, PAD, &wire::PAIR_RESPONSE);
        timing.read = Some(start);
        timing.monitor(&pairing, true, &Err(busy()), at(12));
        timing.management(&pairing, &Err(io::ErrorKind::TimedOut.into()), at(15));
        timing.management(&pairing, &Err(io::ErrorKind::InvalidData.into()), at(16));
        assert_eq!(timing.pairing.tracked, 0);
        assert!(timing.pending.is_empty());
        timing.management(&pairing, &Ok(18), at(20));
        timing.finish_input();
        let retry = &timing.flows[Tx::Retry as usize];
        assert_eq!((retry.rejected, retry.uncertain, retry.accepted), (1, 0, 0));
        assert_eq!(retry.failure.0, [Duration::from_micros(12)]);
        let flow = &timing.flows[Tx::Pairing as usize];
        assert_eq!((flow.rejected, flow.uncertain, flow.accepted), (0, 2, 1));
        assert_eq!(flow.submission.0, [Duration::from_micros(20)]);
        assert_eq!(timing.pairing.tracked, 1);
        for (frame, setup, kind) in [
            (0x88, true, Tx::SetupCommand),
            (0x88, false, Tx::PlayCommand),
            (0xc8, true, Tx::SetupNull),
            (0xc8, false, Tx::PlayNull),
        ] {
            timing.read = Some(start);
            timing.monitor(&[frame], setup, &Ok(()), at(17));
            let flow = &timing.flows[kind as usize];
            assert_eq!(flow.accepted, 1);
            assert_eq!(flow.submission.0, [Duration::from_micros(17)]);
        }
    }

    #[test]
    fn feedback_separates_malformed_unrelated_missing_and_negative_reports() {
        let mut timing = Timing::new(AP);
        let start = Instant::now();
        let now = start + Duration::from_micros(90);
        let encrypt = wire::frame(0x70, AP, PAD, &wire::ENCRYPT_CONFIRM);
        let association = wire::frame(0x10, AP, PAD, &wire::ASSOC_RESPONSE);
        timing.management(&association, &Ok(4), start);
        for cookie in 5..=7 {
            timing.management(&encrypt, &Ok(cookie), start);
        }
        timing.status(&Ok(None), now);
        timing.status(&Err(io::ErrorKind::InvalidData.into()), now);
        timing.status(&Err(io::Error::from_raw_os_error(libc::ENOBUFS)), now);
        assert_eq!(
            (timing.malformed, timing.read_errors, timing.unmatched),
            (1, 1, 0)
        );
        assert_eq!(timing.pending.len(), 3);
        for cookie in [7, 5] {
            let report = feedback::Report {
                cookie,
                peer: PAD,
                reply: Reply::Encryption,
                acked: cookie == 5,
            };
            timing.status(&Ok(Some(report)), now);
        }
        assert_eq!(timing.encryption.ack.0, [Duration::from_micros(90)]);
        assert_eq!(timing.encryption.no_ack.0, [Duration::from_micros(90)]);
        assert_eq!(timing.encryption.missing(), 1);
        assert_eq!(timing.pairing.tracked, 0);
        assert_eq!(timing.flows[Tx::Association as usize].accepted, 1);
    }

    #[test]
    fn feedback_totals_survive_percentile_window_rollover() {
        let mut timing = Timing::new(AP);
        let now = Instant::now();
        let frame = wire::frame(0x70, AP, PAD, &wire::ENCRYPT_CONFIRM);
        for cookie in 0..=WINDOW as u64 + 1 {
            timing.management(&frame, &Ok(cookie), now);
            let report = feedback::Report {
                cookie,
                peer: PAD,
                reply: Reply::Encryption,
                acked: cookie > 0,
            };
            timing.status(&Ok(Some(report)), now);
        }
        let delivery = &timing.encryption;
        assert_eq!(delivery.ack.0.len(), WINDOW);
        assert_eq!(delivery.acknowledged, WINDOW as u64 + 1);
        assert_eq!(delivery.negative, 1);
        assert_eq!(delivery.missing(), 0);
        assert!(timing.pending.is_empty());
    }

    #[test]
    fn feedback_matching_is_bounded_exact_and_single_use() {
        let mut timing = Timing::new(AP);
        let then = Instant::now();
        let now = then + Duration::from_micros(39);
        let mut frame = wire::frame(0x70, AP, PAD, &wire::PAIR_RESPONSE);
        for cookie in 0..=IN_FLIGHT as u64 {
            timing.management(&frame, &Ok(cookie), then);
        }
        assert_eq!(timing.pending.len(), IN_FLIGHT);
        frame[22..24].copy_from_slice(&(32u16 << 4).to_le_bytes());
        let (peer, reply) = frames::tx_reply(&frame, AP, false).unwrap();
        let report = feedback::Report {
            cookie: 1,
            peer,
            reply,
            acked: false,
        };
        for bad in [
            feedback::Report {
                cookie: 0,
                ..report
            }, // evicted
            feedback::Report {
                cookie: u64::MAX,
                ..report
            },
            feedback::Report {
                peer: [4; 6],
                ..report
            },
            feedback::Report {
                reply: Reply::Encryption,
                ..report
            },
        ] {
            timing.status(&Ok(Some(bad)), now);
        }
        assert!(timing.pairing.no_ack.0.is_empty());
        timing.status(&Ok(Some(report)), now);
        timing.status(&Ok(Some(report)), now);
        assert_eq!(timing.pairing.no_ack.0, [Duration::from_micros(39)]);
        assert_eq!(timing.evicted, 1);
        assert_eq!(timing.unmatched, 5);
        assert_eq!(timing.pairing.missing(), IN_FLIGHT as u64);
    }

    #[test]
    #[ignore = "requires an isolated network namespace with only loopback and CAP_NET_RAW"]
    fn linux_wifi_packet_statistics_and_timestamps_on_loopback() -> io::Result<()> {
        use crate::session::wifi::{frames::Kind, hardware::MonitorLayout, socket::Socket};

        let interfaces = std::fs::read_to_string("/proc/net/dev")?;
        let names: Vec<_> = interfaces
            .lines()
            .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim()))
            .collect();
        assert_eq!(names, ["lo"], "run only in a fresh network namespace");
        // A new namespace assigns index 1 to lo. Use the real packet filter
        // and synthetic polls. The Ethernet type lands in radiotap padding.
        let rx = Socket::monitor_fd(1, AP, MonitorLayout::Extended)?;
        let tx = Socket::monitor_fd(1, AP, MonitorLayout::Extended)?;
        socket::setsockopt(&rx, socket::sockopt::RcvBuf, &4096)?;
        let mut clock = ReceiveClock::start(&rx);
        let mut timing = Timing::new(AP);
        let mut poll = vec![0; 24];
        poll[2] = 24;
        poll[4..8].copy_from_slice(&0x8000_0001u32.to_le_bytes());
        poll[12..14].copy_from_slice(&0x88b5u16.to_be_bytes());
        poll.extend(wire::frame(0x01c8, PAD, AP, &[1, 0]));
        poll[40..46].copy_from_slice(&AP);
        for _ in 0..256 {
            socket::send(tx.as_raw_fd(), &poll, MsgFlags::empty())?;
        }
        let mut buf = [0; 4096];
        let n = clock.receive(&rx, &mut buf, Some(&mut timing))?;
        assert_eq!(&buf[..n], poll);
        assert!(matches!(
            frames::parse(&mut buf[..n], AP, MonitorLayout::Extended)
                .unwrap()
                .kind,
            Kind::Poll { tid: 1, .. }
        ));
        assert_eq!(timing.queue.0.len(), 1);
        assert_eq!(timing.reads, 1);
        let counts = packet_stats(&rx)?;
        assert!(counts.tp_packets > counts.tp_drops);
        assert!(counts.tp_drops > 0);
        assert_eq!(packet_stats(&rx)?.tp_drops, 0);
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and receive timestamps"]
    fn linux_wifi_filter_timestamped_receive_preserves_bytes_and_truncation() -> io::Result<()> {
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd = OwnedFd::from(rx);
        let mut buf = [0; 32];
        let mut timing = Timing::new(AP);
        let mut clock = ReceiveClock {
            control: nix::cmsg_space!(libc::timespec),
            max_queue_us: None,
        };
        tx.send(&[7; 32])?;
        assert_eq!(clock.receive(&fd, &mut buf, Some(&mut timing))?, 32);
        assert_eq!(buf, [7; 32]);
        assert!(timing.queue.0.is_empty()); // missing timestamps are never invented
        assert!(clock.max_queue_us.is_none());
        clock = ReceiveClock::start(&fd);
        tx.send(&[6; 32])?;
        assert_eq!(clock.receive(&fd, &mut buf, None)?, 32);
        assert!(clock.max_queue_us.is_some());
        let mut timing = Timing::new(AP);
        for val in 0..4 {
            tx.send(&[val; 32])?;
            assert_eq!(clock.receive(&fd, &mut buf, Some(&mut timing))?, 32);
            assert_eq!(buf, [val; 32]);
            assert!(timing.read.is_some());
            timing.rejected(Rejection::Radiotap);
            timing.finish_input();
        }
        assert_eq!(timing.queue.0.len(), 4);
        tx.send(&[1; 33])?;
        assert_eq!(clock.receive(&fd, &mut buf, Some(&mut timing))?, 33);
        assert_eq!(timing.truncated, 1);
        assert!(timing.read.is_none());
        timing.rejected(Rejection::ShortFrame);
        tx.send(&[])?;
        assert_eq!(clock.receive(&fd, &mut buf, Some(&mut timing))?, 0);
        assert_eq!(
            clock.receive(&fd, &mut buf, Some(&mut timing)),
            Err(Errno::EAGAIN)
        );
        assert_eq!(timing.queue.0.len(), 4);
        assert_eq!(timing.reads, 4);
        assert_eq!(timing.rejections[Rejection::Radiotap as usize], 4);
        assert_eq!(timing.rejections[Rejection::ShortFrame as usize], 0);
        assert!(timing.read.is_none());
        Ok(())
    }
}
