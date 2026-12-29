// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Optional, receive-only trace. The packet socket is independent of the
//! controller loop. Only reconstructed headers ever leave the reader.
use super::*;
use nix::libc;
use serde::{Deserialize, Serialize};
use std::{fs::File, os::fd::OwnedFd, sync::mpsc, thread};

const LIMIT: usize = 8 * 1024 * 1024;
const SNAPLEN: usize = 64;
const AP: Mac = [2, 0, 0, 0, 0, 1];
const PAD: Mac = [2, 0, 0, 0, 0, 2];
const BROADCAST: Mac = [255; 6];

pub(super) struct Trace {
    file: File,
    remaining: usize,
    pub path: PathBuf,
    dual: bool,
}

impl Trace {
    pub fn create(report: &Path) -> io::Result<Self> {
        Self::open(report, false)
    }

    pub fn open(report: &Path, dual: bool) -> io::Result<Self> {
        let path = report.with_added_extension(if dual { "pcapng" } else { "pcap" });
        let mut file = log::private_file(&path)?;
        if dual {
            let head = ng::header();
            file.write_all(&head)?;
            return Ok(Self {
                file,
                remaining: LIMIT - head.len(),
                path,
                dual,
            });
        }
        // Little-endian microsecond PCAP, link type IEEE802_11_RADIOTAP.
        for word in [0xa1b2c3d4u32, 0x00040002, 0, 0, SNAPLEN as u32, 127] {
            file.write_all(&word.to_le_bytes())?;
        }
        println!("  Saving wireless headers to {}", path.display());
        Ok(Self {
            file,
            remaining: LIMIT - 24,
            dual,
            path,
        })
    }

    #[cfg(test)]
    pub fn append(&mut self, batch: &Batch) -> io::Result<()> {
        self.save(Some(batch), None)
    }

    pub fn save(&mut self, first: Option<&Batch>, second: Option<&Batch>) -> io::Result<()> {
        let merged;
        let bytes: &[u8] = if self.dual {
            merged = ng::merge(first, second);
            &merged
        } else {
            &first.ok_or(io::ErrorKind::InvalidInput)?.bytes
        };
        self.remaining = self
            .remaining
            .checked_sub(bytes.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        self.file.write_all(bytes)?;
        self.file.sync_data()
    }
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(default)]
pub(in crate::session::wifi) struct Summary {
    pub independent: bool,
    pub multiple_peers: bool,
    pub channel: u8,
    pub records: u32,
    pub to_ap: u32,
    pub from_ap: u32,
    pub protected_to_ap: u32,
    pub protected_from_ap: u32,
    pub retries: u32,
    pub tx_status: u32,
    pub protected_tx_acked: u32,
    pub protected_tx_failed: u32,
    pub timestamped: u32,
    pub max_queue_us: Option<u64>,
    pub omitted: u32,
    pub drops: Option<u32>,
    pub limited: bool,
    pub observer_limit: bool,
    pub beacons: u32,
    pub start_us: Option<u64>,
    pub end_us: Option<u64>,
    pub max_gap_us: Option<u64>,
    pub ack: u32,
    pub rts: u32,
    pub cts: u32,
    pub power_save: u32,
    pub polls: u32,
    pub legacy: u32,
    pub ht: u32,
}

impl Summary {
    pub fn show(&self) {
        let source = if self.independent {
            "Independent observer"
        } else {
            "Local monitor"
        };
        println!(
            "  {source} on channel {}  |  {} captured headers, {} retries, {} TX reports",
            self.channel, self.records, self.retries, self.tx_status
        );
        println!(
            "  To AP {} ({} protected), from AP {} ({} protected), omitted {}, socket drops {}",
            self.to_ap,
            self.protected_to_ap,
            self.from_ap,
            self.protected_from_ap,
            self.omitted,
            self.drops
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string())
        );
        if !self.independent && self.protected_from_ap > 0 {
            println!(
                "  Protected TX reports in this capture interval  {} positive, {} negative. Match individual commands by sequence and time.",
                self.protected_tx_acked, self.protected_tx_failed
            );
        }
        if self.records != 0 && self.start_us.is_some() {
            println!(
                "  ACK {}, RTS {}, CTS {}, power save {}, polls {}, legacy rate {}, HT {}, longest gap {} ms",
                self.ack,
                self.rts,
                self.cts,
                self.power_save,
                self.polls,
                self.legacy,
                self.ht,
                self.max_gap_us.map_or_else(
                    || "unknown".to_owned(),
                    |v| format!("{:.1}", v as f64 / 1000.)
                )
            );
        }
        if self.observer_limit {
            println!("  Independent coverage ends at the scheduled Wi-Fi handback.");
        }
        if self.independent && self.records > 0 && self.records == self.beacons {
            println!(
                "  Only beacons captured. This segment cannot establish controller traffic or delivery."
            );
        }
        if self.multiple_peers {
            println!("  Multiple peers observed. Per-controller comparisons are inconclusive.");
        }
        if self.limited {
            println!("  Capture reached the file size limit.");
        } else if self.records == 0 {
            println!("  No matching headers captured. Check channel and monitor support.");
        }
    }
}

// Bind only after filtering on the selected Xbox address. Userspace also
// verifies the BSSID and direction, and rejects malformed/unknown layouts.
fn filter(fd: &OwnedFd, mac: Mac) -> io::Result<()> {
    use libc::{BPF_H, BPF_IND, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W};
    let mut program = socket::radiotap_filter();
    let op = |code: u32, k, jf| libc::sock_filter {
        code: code as u16,
        k,
        jt: 0,
        jf,
    };
    for offset in [4, 10] {
        program.extend([
            op(BPF_LD | BPF_W | BPF_IND, offset, 0),
            op(
                BPF_JMP | BPF_JEQ | BPF_K,
                u32::from_be_bytes(mac[..4].try_into().unwrap()),
                3,
            ),
            op(BPF_LD | BPF_H | BPF_IND, offset + 4, 0),
            op(
                BPF_JMP | BPF_JEQ | BPF_K,
                u16::from_be_bytes([mac[4], mac[5]]).into(),
                1,
            ),
            op(BPF_RET | BPF_K, u32::MAX, 0),
        ]);
    }
    program.push(op(BPF_RET | BPF_K, 0, 0));
    socket::attach_filter(fd, &mut program)
}

pub(super) struct Batch {
    bytes: Vec<u8>,
    pub summary: Summary,
    pub error: Option<io::Error>,
}

impl Batch {
    fn receive_error(&mut self, error: io::Error, expired: bool) {
        // The observer owner publishes expiry before dropping its monitor.
        // A poll already in flight may then see a socket hangup.
        if self.summary.independent && expired && socket::capture_ended(&error) {
            self.summary.observer_limit = true;
        } else {
            self.error = Some(error);
        }
    }

    #[cfg(test)]
    pub(super) fn synthetic(summary: Summary, mac: Mac, packets: Vec<(u64, Vec<u8>)>) -> Self {
        let mut batch = Self {
            bytes: vec![],
            summary,
            error: None,
        };
        for (us, packet) in packets {
            batch
                .record(&packet, mac, Duration::from_micros(us))
                .unwrap();
        }
        batch
    }

    // Keep the measured frame length but truncate the saved packet at the
    // MAC header. Never copy opaque radiotap fields, FCS or any frame body.
    fn record(&mut self, packet: &[u8], mac: Mac, elapsed: Duration) -> Option<()> {
        let &[0, _, lo, hi] = packet.first_chunk()? else {
            return None;
        };
        let (rt, frame) = packet.split_at_checked(u16::from_le_bytes([lo, hi]) as usize)?;
        let rt = frames::capture_metadata(rt).ok()?;
        let stats = &mut self.summary;
        let mhz = interface::frequency(stats.channel) as u16;
        if rt.mhz.is_some_and(|m| m != mhz) || (stats.independent && rt.tx.is_some()) {
            return None;
        }
        let frame = if rt.flags & 16 == 0 {
            frame
        } else {
            frame.split_last_chunk::<4>()?.0
        };
        let first = frame.first_chunk::<10>()?;
        let to_ap = first[4..10] == mac;
        let mut header = [0u8; 26];
        header[..4].copy_from_slice(&first[..4]);
        let len = match first[0] {
            0xc4 | 0xd4 if to_ap && frame.len() == 10 => {
                header[4..10].copy_from_slice(&AP);
                10
            }
            0xb4 if frame.len() == 16 && to_ap != (frame[10..16] == mac) => 16,
            0x00 | 0x10 | 0x20 | 0x30 | 0x40 | 0x50 | 0x70 | 0x80 | 0xa0 | 0xb0 | 0xc0 | 0x08
            | 0x48 | 0x88 | 0xc8 => {
                let h = frame.first_chunk::<24>()?;
                if !frames::xbox_destination(h, mac) || to_ap == (h[10..16] == mac) || h[1] & 3 == 3
                {
                    return None;
                }
                header[16..22].copy_from_slice(&AP);
                header[22..24].copy_from_slice(&h[22..24]);
                if matches!(h[0], 0x88 | 0xc8) {
                    header[24..26].copy_from_slice(frame.get(24..26)?);
                    26
                } else {
                    24
                }
            }
            _ => return None,
        };
        if len >= 16 {
            let broadcast = first[4..10] == BROADCAST;
            header[4..10].copy_from_slice(if to_ap {
                &AP
            } else if broadcast {
                &BROADCAST
            } else {
                &PAD
            });
            header[10..16].copy_from_slice(if to_ap { &PAD } else { &AP });
        }
        let begin = self.bytes.len();
        self.bytes.resize(begin + 16 + 8, 0);
        let data = begin + 16;
        let mut present = 1u32 << 3;
        if let Some(rate) = rt.rate.filter(|r| (1..=127).contains(r)) {
            stats.legacy += 1;
            present |= 1 << 2;
            self.bytes.extend([rate, 0]); // align CHANNEL
        }
        self.bytes.extend(mhz.to_le_bytes());
        self.bytes
            .extend(if mhz > 3000 { 0x0100u16 } else { 0x0080u16 }.to_le_bytes());
        if let Some(dbm) = rt.signal {
            present |= 1 << 5;
            self.bytes.push(dbm as u8);
        }
        if let Some((ack, retries)) = rt.tx {
            stats.tx_status += 1;
            if !to_ap && first[1] & 0x40 != 0 && first[0] == 0x88 {
                stats.protected_tx_acked += u32::from(ack);
                stats.protected_tx_failed += u32::from(!ack);
            }
            present |= 1 << 15;
            if !(self.bytes.len() - data).is_multiple_of(2) {
                self.bytes.push(0);
            }
            self.bytes.extend(u16::from(!ack).to_le_bytes());
            if let Some(n) = retries {
                present |= 1 << 17;
                self.bytes.push(n);
            }
        }
        if let frames::CaptureRate::Ht {
            index,
            bandwidth,
            short_gi,
        } = rt.capture_rate
        {
            present |= 1 << 19;
            let known = 2 | u8::from(bandwidth.is_some()) | (u8::from(short_gi.is_some()) << 2);
            let flags = bandwidth.unwrap_or(0) | (u8::from(short_gi.unwrap_or(false)) << 2);
            self.bytes.extend([known, flags, index]);
            stats.ht += 1;
        }
        let metadata = self.bytes.len() - data;
        self.bytes[data + 2..data + 4].copy_from_slice(&(metadata as u16).to_le_bytes());
        self.bytes[data + 4..data + 8].copy_from_slice(&present.to_le_bytes());
        self.bytes.extend(&header[..len]);
        debug_assert!(metadata + len <= SNAPLEN);
        for (word, bytes) in [
            elapsed.as_secs() as u32,
            elapsed.subsec_micros(),
            (metadata + len) as u32,
            (metadata + frame.len()) as u32,
        ]
        .into_iter()
        .zip(self.bytes[begin..data].as_chunks_mut::<4>().0)
        {
            bytes.copy_from_slice(&word.to_le_bytes());
        }
        stats.beacons += u32::from(first[0] == 0x80);
        stats.ack += u32::from(first[0] == 0xd4);
        stats.rts += u32::from(first[0] == 0xb4);
        stats.cts += u32::from(first[0] == 0xc4);
        stats.power_save += u32::from(to_ap && first[1] & 0x10 != 0);
        stats.polls += u32::from(to_ap && first[0] == 0xc8);
        stats.records += 1;
        stats.retries += u32::from(first[1] & 8 != 0);
        let protected = u32::from(first[1] & 0x40 != 0);
        if to_ap {
            stats.to_ap += 1;
            stats.protected_to_ap += protected;
        } else {
            stats.from_ap += 1;
            stats.protected_from_ap += protected;
        }
        Some(())
    }
}

// The worker already holds only sanitized records. Neither analysis nor
// PCAPNG export needs permission to see the original receive buffer.
#[derive(Clone, Copy)]
pub(super) struct Frame<'a> {
    pub us: u64,
    packet: &'a [u8],
    wire: u32,
}

impl Frame<'_> {
    pub fn header(&self) -> &[u8] {
        &self.packet[usize::from(self.packet[2])..]
    }
    pub fn mac_bytes(&self) -> u32 {
        self.wire - u32::from(self.packet[2])
    }
    pub fn to_ap(self) -> bool {
        self.header()[4..10] == AP
    }
    pub fn tx(&self) -> Option<(bool, Option<u8>)> {
        frames::radiotap(&self.packet[..self.packet[2] as usize])
            .ok()?
            .tx
    }
}

impl Batch {
    pub fn frames(&self) -> impl Iterator<Item = Frame<'_>> {
        let mut records = self.bytes.as_slice();
        std::iter::from_fn(move || {
            let (head, data) = records.split_first_chunk::<16>()?;
            let [s, us, n, wire] = std::array::from_fn(|i| {
                u32::from_le_bytes(head[i * 4..i * 4 + 4].try_into().unwrap())
            });
            let (packet, next) = data.split_at_checked(n as usize)?;
            records = next;
            Some(Frame {
                us: u64::from(s) * 1_000_000 + u64::from(us),
                packet,
                wire,
            })
        })
    }
}

mod ng {
    use super::*;

    fn block(out: &mut Vec<u8>, kind: u32, fill: impl FnOnce(&mut Vec<u8>)) {
        let start = out.len();
        out.extend(kind.to_le_bytes());
        out.extend([0; 4]);
        fill(out);
        out.resize(out.len().next_multiple_of(4), 0);
        let len = ((out.len() - start + 4) as u32).to_le_bytes();
        out[start + 4..start + 8].copy_from_slice(&len);
        out.extend(len);
    }

    pub fn header() -> Vec<u8> {
        let mut bytes = Vec::new();
        block(&mut bytes, 0x0a0d0d0a, |v| {
            v.extend(0x1a2b3c4du32.to_le_bytes());
            v.extend([1, 0, 0, 0]);
            v.extend([255; 8]);
        });
        // Fixed labels only. Default timestamp resolution is microseconds.
        for label in ["local", "observer"] {
            block(&mut bytes, 1, |v| {
                v.extend(127u32.to_le_bytes());
                v.extend((SNAPLEN as u32).to_le_bytes());
                v.extend(2u16.to_le_bytes());
                v.extend((label.len() as u16).to_le_bytes());
                v.extend(label.as_bytes());
                v.resize(v.len().next_multiple_of(4), 0);
                v.extend([0; 4]);
            });
        }
        bytes
    }

    pub fn merge(a: Option<&Batch>, b: Option<&Batch>) -> Vec<u8> {
        let mut local = a.into_iter().flat_map(Batch::frames).peekable();
        let mut observer = b.into_iter().flat_map(Batch::frames).peekable();
        let mut bytes = Vec::new();
        loop {
            let (id, frame) = match (local.peek(), observer.peek()) {
                (None, None) => break,
                (None, Some(_)) => (1u32, observer.next()),
                (Some(x), Some(y)) if y.us < x.us => (1, observer.next()),
                _ => (0, local.next()),
            };
            let Some(frame) = frame else { break };
            block(&mut bytes, 6, |v| {
                for n in [
                    id,
                    (frame.us >> 32) as u32,
                    frame.us as u32,
                    frame.packet.len() as u32,
                    frame.wire,
                ] {
                    v.extend(n.to_le_bytes());
                }
                v.extend(frame.packet);
            });
        }
        bytes
    }
}

pub(super) struct Reader {
    fd: OwnedFd,
    start: Instant,
    mac: Mac,
    limit: usize,
    summary: Summary,
}

pub(super) struct Worker {
    stop: mpsc::Sender<()>,
    reader: thread::JoinHandle<Batch>,
}

impl Worker {
    pub fn finished(&self) -> bool {
        self.reader.is_finished()
    }

    pub fn finish(self) -> io::Result<Batch> {
        drop(self.stop);
        self.reader
            .join()
            .map_err(|_| io::Error::other("wireless capture stopped unexpectedly"))
    }
}

impl Reader {
    pub fn start(
        trace: &Trace,
        start: Instant,
        monitor: u32,
        mac: Mac,
        channel: u8,
        independent: bool,
        expired: Option<std::sync::Arc<AtomicBool>>,
    ) -> io::Result<Worker> {
        // An AF_PACKET bind with index zero would cover every interface.
        if monitor == 0 || !interface::CHANNELS.contains(&channel) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let capture = Self {
            fd: socket::Socket::filtered_fd(monitor, |fd| filter(fd, mac))?,
            start,
            mac,
            // An enhanced packet adds at most 19 bytes to each classic
            // record (minimum 38 bytes). Reserve space for both sources.
            limit: if trace.dual {
                trace.remaining / 3
            } else {
                trace.remaining
            },
            summary: Summary {
                channel,
                independent,
                ..Default::default()
            },
        };
        let (stop, signal) = mpsc::channel();
        let reader =
            thread::Builder::new().spawn(move || capture.read(signal, expired.as_deref()))?;
        Ok(Worker { stop, reader })
    }

    fn read(self, stop: mpsc::Receiver<()>, expired: Option<&AtomicBool>) -> Batch {
        let handed_back = || expired.is_some_and(|flag| flag.load(Ordering::Acquire));
        let mut packet = [0u8; 16384];
        let mut clock = timing::ReceiveClock::start(&self.fd);
        let mut previous = Duration::ZERO;
        let mut drain = 128;
        let mut peer = None;
        let mut batch = Batch {
            bytes: Vec::new(),
            summary: Summary {
                start_us: Some(self.start.elapsed().as_micros() as u64),
                ..self.summary
            },
            error: None,
        };
        loop {
            if handed_back() {
                batch.summary.observer_limit = true;
                break;
            }
            if batch.bytes.len() + 16 + SNAPLEN > self.limit {
                batch.summary.limited = true;
                break;
            }
            // Keep a final disassociation or TX report queued when the
            // trial ended. Bound shutdown even on a continuously busy link.
            let stopping = stop.try_recv() != Err(mpsc::TryRecvError::Empty);
            let timeout = if stopping {
                if drain == 0 {
                    break;
                }
                drain -= 1;
                Duration::ZERO
            } else {
                Duration::from_millis(20)
            };
            match socket::Socket::capture_fd(&self.fd, &mut packet, timeout, &mut clock) {
                Ok(Some(n)) => {
                    let elapsed = self.start.elapsed();
                    let delay = clock
                        .max_queue_us
                        .filter(|&us| Duration::from_micros(us) <= elapsed);
                    let at = previous.max(elapsed - Duration::from_micros(delay.unwrap_or(0)));
                    if batch.record(&packet[..n], self.mac, at).is_none() {
                        batch.summary.omitted += 1;
                    } else {
                        // Only compare peer addresses in the reader. Neither
                        // the real peer nor a stable hash leaves this thread.
                        let h = &packet[usize::from(u16::from_le_bytes([packet[2], packet[3]]))..n];
                        if matches!(h[0], 0x88 | 0xc8 | 0x70 | 0x00 | 0x10 | 0x20 | 0x30) {
                            let other: Mac = if h[4..10] == self.mac {
                                h[10..16].try_into().unwrap()
                            } else {
                                h[4..10].try_into().unwrap()
                            };
                            if other[0] & 1 == 0 && *peer.get_or_insert(other) != other {
                                batch.summary.multiple_peers = true
                            }
                        }
                        if previous != Duration::ZERO {
                            let gap = (at - previous).as_micros() as u64;
                            batch.summary.max_gap_us = batch.summary.max_gap_us.max(Some(gap));
                        }
                        previous = at;
                        batch.summary.timestamped += u32::from(delay.is_some());
                        batch.summary.max_queue_us = batch.summary.max_queue_us.max(delay);
                    }
                }
                Ok(None) if stopping => break,
                Ok(None) => (),
                Err(error) => {
                    batch.receive_error(error, handed_back());
                    break;
                }
            }
        }
        batch.summary.end_us = Some(self.start.elapsed().as_micros() as u64);
        batch.summary.drops = timing::packet_stats(&self.fd).ok().map(|p| p.tp_drops);
        batch
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixDatagram},
    };

    const REAL: Mac = [0x62, 0x45, 0xbd, 0x12, 0x34, 0x56];
    const PEER: Mac = [0x7e, 0x55, 0x66, 0x66, 0x55, 0x44];

    fn packet() -> Vec<u8> {
        // TSFT, flags (FCS present), rate, channel and signal. The TSFT and
        // driver-specific tail must not escape with the reconstructed header.
        let mut bytes = vec![0, 0, 28, 0, 47, 0, 0, 0];
        bytes.extend(b"sensitive".iter().take(8));
        bytes.extend([16, 12, 0x6c, 9, 0x80, 0, 201]);
        bytes.extend(b"extra");
        let mut header = wire::header(0x4988, PEER, REAL);
        header[16..22].copy_from_slice(&REAL);
        header[22..24].copy_from_slice(&[0x10, 0x24]);
        bytes.extend(header);
        bytes.extend([6, 0]);
        bytes.extend(b"private body and FCS");
        bytes
    }

    fn batch() -> Batch {
        Batch {
            bytes: vec![],
            summary: Summary {
                channel: 1,
                ..Default::default()
            },
            error: None,
        }
    }

    #[test]
    fn handback_mid_capture_preserves_frames_and_distinguishes_real_errors() {
        for (independent, expired, errno, planned) in [
            (true, true, libc::ENETDOWN, true),
            (true, true, libc::ENODEV, true),
            (true, false, libc::ENETDOWN, false),
            (false, true, libc::ENETDOWN, false),
            (true, true, libc::EIO, false),
        ] {
            let mut b = batch();
            b.summary.independent = independent;
            b.record(&packet(), REAL, Duration::from_secs(1)).unwrap();
            b.receive_error(io::Error::from_raw_os_error(errno), expired);
            assert_eq!(b.summary.observer_limit, planned);
            assert_eq!(b.error.is_none(), planned);
            assert_eq!(b.frames().count(), 1);
        }
    }

    #[test]
    fn private_pcap_preserves_relative_time_direction_and_length_without_identifiers_or_bodies()
    -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-pcap-XXXXXX")?;
        let report = dir.join("one.jsonl");
        let mut trace = Trace::create(&report)?;
        assert_eq!(trace.path.metadata()?.permissions().mode() & 0o777, 0o600);
        let mut batch = batch();
        let data = packet();
        batch
            .record(&data, REAL, Duration::from_micros(1_000_432))
            .unwrap();
        assert_eq!(batch.summary.protected_to_ap, 1);
        assert_eq!(batch.summary.retries, 1);
        trace.append(&batch)?;
        assert_eq!(
            Trace::create(&report).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        let file = fs::read(&trace.path)?;
        let words: Vec<_> = file[..40]
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes)
            .collect();
        assert_eq!(&words[..8], &[0xa1b2c3d4, 0x40002, 0, 0, 64, 127, 1, 432]);
        let saved = &file[40..];
        assert_eq!(saved.len(), words[8] as usize);
        let (rt, frame) = saved.split_at(saved[2] as usize);
        assert_eq!(words[9] as usize, rt.len() + data.len() - 28 - 4);
        let parsed = frames::radiotap(rt).unwrap();
        assert_eq!(
            (parsed.signal, parsed.mhz, parsed.rate),
            (Some(-55), Some(2412), Some(12))
        );
        assert_eq!(frame.len(), 26);
        assert_eq!(&frame[..2], &[0x88, 0x49]);
        assert_eq!(&frame[4..10], &AP);
        assert_eq!(&frame[10..16], &PAD);
        assert_eq!(&frame[16..22], &AP);
        assert_eq!(&frame[22..], &[0x10, 0x24, 6, 0]);
        for secret in [
            REAL.as_slice(),
            &PEER,
            b"sensitiv",
            b"extra",
            b"private",
            b"FCS",
        ] {
            assert!(!file.windows(secret.len()).any(|v| v == secret));
        }
        fs::remove_dir_all(dir)
    }

    #[test]
    #[ignore = "requires tcpdump to read a synthetic capture offline"]
    fn tcpdump_recognizes_scrubbed_radiotap_headers() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-tcpdump-XXXXXX")?;
        let mut trace = Trace::create(&dir.join("report.jsonl"))?;
        let mut batch = batch();
        batch
            .record(&packet(), REAL, Duration::from_secs(1))
            .unwrap();
        trace.append(&batch)?;
        let decoded = Command::new("tcpdump")
            .args(["-tt", "-nn", "-e", "-r"])
            .arg(&trace.path)
            .output()?;
        fs::remove_dir_all(dir)?;
        let text = String::from_utf8_lossy(&decoded.stdout);
        assert!(decoded.status.success(), "{:?}", decoded.stderr);
        assert!(
            text.contains("2412 MHz") && text.contains("-55dBm"),
            "{text}"
        );
        assert!(
            text.contains("02:00:00:00:00:01") && text.contains("02:00:00:00:00:02"),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn both_interfaces_are_private_header_only_and_synchronized() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-merged-XXXXXX")?;
        let report = dir.join("report");
        let mut trace = Trace::open(&report, true)?;
        assert_eq!(trace.path.metadata()?.permissions().mode() & 0o777, 0o600);
        assert!(trace.path.ends_with("report.pcapng"));
        let (mut local, mut independent) = (batch(), batch());
        independent.summary.independent = true;
        for us in [20, 40] {
            local
                .record(&packet(), REAL, Duration::from_micros(us))
                .unwrap();
        }
        // HT, MCS 7 with a short guard interval and 40 MHz bandwidth.
        let mut ht = vec![0, 0, 11, 0, 0, 0, 8, 0, 7, 5, 7];
        ht.extend(&packet()[28..]);
        independent
            .record(&ht, REAL, Duration::from_micros(30))
            .unwrap();
        assert_eq!(independent.summary.ht, 1);
        trace.save(Some(&local), Some(&independent))?;
        trace.save(None, None)?;
        let bytes = fs::read(&trace.path)?;
        for secret in [REAL.as_slice(), &PEER, b"private body", b"FCS"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret));
        }
        let mut rest = bytes.as_slice();
        let mut frames = Vec::new();
        let mut labels = Vec::new();
        while !rest.is_empty() {
            let word = |i: usize| u32::from_le_bytes(rest[i..i + 4].try_into().unwrap());
            let n = word(4) as usize;
            assert_eq!(n % 4, 0);
            assert_eq!(word(n - 4), n as u32);
            match word(0) {
                0x0a0d0d0a => assert_eq!(word(8), 0x1a2b3c4d),
                1 => {
                    assert_eq!(word(8), 127);
                    labels.push(&rest[20..20 + (word(16) >> 16) as usize])
                }
                6 => {
                    frames.push((word(8), word(16)));
                    assert_eq!(word(12), 0);
                    let rt = rest[30] as usize;
                    assert_eq!(word(20) as usize, rt + 26);
                    if word(8) == 1 {
                        let meta = frames::capture_metadata(&rest[28..28 + rt]).unwrap();
                        assert!(matches!(
                            meta.capture_rate,
                            frames::CaptureRate::Ht {
                                index: 7,
                                bandwidth: Some(1),
                                short_gi: Some(true)
                            }
                        ));
                    }
                    assert!(rest[28 + rt + 26..n - 4].iter().all(|&b| b == 0));
                }
                _ => panic!("unexpected block"),
            }
            rest = &rest[n..];
        }
        assert_eq!(labels, [b"local".as_slice(), b"observer"]);
        assert_eq!(frames, [(0, 20), (1, 30), (0, 40)]);
        fs::remove_dir_all(dir)
    }

    #[test]
    #[ignore = "requires tcpdump to read a synthetic capture offline"]
    fn tcpdump_recognizes_two_sanitized_interfaces() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-merged-reader-XXXXXX")?;
        let mut trace = Trace::open(&dir.join("report"), true)?;
        let mut local = batch();
        let mut observer = batch();
        observer.summary.independent = true;
        local
            .record(&packet(), REAL, Duration::from_micros(100))
            .unwrap();
        observer
            .record(&packet(), REAL, Duration::from_micros(80))
            .unwrap();
        trace.save(Some(&local), Some(&observer))?;
        let out = Command::new("tcpdump")
            .args(["-tt", "-nn", "-e", "-r"])
            .arg(&trace.path)
            .output()?;
        fs::remove_dir_all(dir)?;
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{:?}", out.stderr);
        assert_eq!(text.lines().count(), 2, "{text}");
        assert_eq!(text.matches("02:00:00:00:00:01").count(), 4, "{text}");
        Ok(())
    }

    #[test]
    fn every_saved_subtype_has_only_aliases_and_no_body_in_both_capture_modes() {
        // Include control frames with no third address, null data with
        // control fields, beacons and management frames containing names.
        for independent in [false, true] {
            for subtype in [
                0x00, 0x10, 0x20, 0x30, 0x40, 0x50, 0x70, 0x80, 0xa0, 0xb0, 0xc0, 0x08, 0x48, 0x88,
                0xc8, 0xb4, 0xc4, 0xd4,
            ] {
                let len = match subtype {
                    0xc4 | 0xd4 => 10,
                    0xb4 => 16,
                    0x88 | 0xc8 => 26,
                    _ => 24,
                };
                for to_ap in [true, false] {
                    let (from, to) = if to_ap { (PEER, REAL) } else { (REAL, PEER) };
                    let mut rt = vec![0, 0, 9, 0, 2, 0, 0, 0, 16];
                    let mut header = wire::header(subtype, from, to);
                    header[16..22].copy_from_slice(&REAL);
                    rt.extend(&header[..len.min(24)]);
                    if len == 26 {
                        rt.extend([6, 0]);
                    }
                    if len >= 24 {
                        rt.extend(b"private-ssid secret-credential controller-input");
                        rt.extend(REAL);
                        rt.extend(PEER);
                    }
                    rt.extend(b"FCS!");
                    let mut batch = batch();
                    batch.summary.independent = independent;
                    let result = batch.record(&rt, REAL, Duration::ZERO);
                    if len == 10 && !to_ap {
                        assert!(result.is_none() && batch.bytes.is_empty());
                        continue;
                    }
                    result.unwrap();
                    let record = &batch.bytes[16..];
                    let (radio, saved) = record.split_at(record[2] as usize);
                    assert_eq!(radio, [0, 0, 12, 0, 8, 0, 0, 0, 0x6c, 9, 0x80, 0]);
                    assert_eq!(saved.len(), len);
                    assert_eq!(saved[4..10], if to_ap { AP } else { PAD });
                    if len >= 16 {
                        assert_eq!(saved[10..16], if to_ap { PAD } else { AP });
                    }
                    if len >= 24 {
                        assert_eq!(saved[16..22], AP);
                    }
                    for secret in [
                        REAL.as_slice(),
                        &PEER,
                        b"private",
                        b"secret",
                        b"controller",
                        b"FCS!",
                    ] {
                        assert!(!batch.bytes.windows(secret.len()).any(|s| s == secret));
                    }
                }
            }
        }
    }

    #[test]
    fn queued_controller_data_keeps_only_the_scrubbed_header() {
        let mut batch = batch();
        let mut data = packet();
        data[28 + 16] &= !2;
        batch.record(&data, REAL, Duration::ZERO).unwrap();
        assert_eq!(batch.summary.protected_to_ap, 1);
        let saved = &batch.bytes[16..];
        let frame = &saved[saved[2] as usize..];
        assert_eq!(frame.len(), 26);
        assert_eq!(&frame[4..10], &AP);
        assert_eq!(&frame[10..16], &PAD);
        assert_eq!(&frame[16..22], &AP);
        data[28 + 17] ^= 1;
        assert!(batch.record(&data, REAL, Duration::ZERO).is_none());
    }

    #[test]
    fn reject_unrelated_truncated_corrupt_and_wrong_channel_frames() {
        let mut batch = batch();
        let packet = packet();
        let mut reject = |data: &[u8]| assert!(batch.record(data, REAL, Duration::ZERO).is_none());
        for i in 0..28 + 26 + 4 {
            reject(&packet[..i]);
        }
        for (offset, value) in [
            (0, 1),
            (2, 5),
            (3, 255),
            (16, 0x40),
            (18, 0),
            (28, 0xff),
            (29, 3),
            (32, 1),
            (44, 0),
        ] {
            let mut data = packet.clone();
            data[offset] = value;
            reject(&data);
        }
        assert!(batch.bytes.is_empty());
        assert_eq!(batch.summary.records, 0);
    }

    #[test]
    fn local_tx_status_does_not_count_as_an_independent_observation() {
        let mut batch = batch();
        let mut data = vec![0, 0, 11, 0, 0, 0x80, 2, 0, 1, 0, 3];
        data.extend(wire::frame(0x70, REAL, PEER, &wire::ENCRYPT_CONFIRM));
        batch.summary.independent = true;
        assert!(batch.record(&data, REAL, Duration::ZERO).is_none());
        batch.summary.independent = false;
        batch.record(&data, REAL, Duration::ZERO).unwrap();
        assert_eq!((batch.summary.tx_status, batch.summary.from_ap), (1, 1));
        let saved = &batch.bytes[16..];
        let (rt, frame) = saved.split_at(saved[2] as usize);
        assert_eq!(frames::radiotap(rt).unwrap().tx, Some((false, Some(3))));
        assert_eq!(frame.len(), 24);
        assert_eq!(&frame[4..10], &PAD);
        assert_eq!(&frame[10..16], &AP);
    }

    #[test]
    fn protected_data_status_excludes_management_and_unconfirmed_copies() {
        let mut batch = batch();
        for (subtype, flags) in [(0x4288, 0), (0x4288, 1), (0x70, 1), (0x288, 1)] {
            let mut data = vec![0, 0, 10, 0, 0, 0x80, 0, 0, flags, 0];
            data.extend(wire::frame(subtype, REAL, PEER, &[0; 8]));
            batch.record(&data, REAL, Duration::ZERO).unwrap();
        }
        assert_eq!(batch.summary.tx_status, 4);
        assert_eq!(batch.summary.protected_tx_acked, 1);
        assert_eq!(batch.summary.protected_tx_failed, 1);
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and socket filters"]
    fn linux_wifi_filter_capture_only_reads_selected_radio_and_bounds_size() -> io::Result<()> {
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd = OwnedFd::from(rx);
        filter(&fd, REAL)?;
        let mut unrelated = packet();
        unrelated[32] ^= 0x10;
        tx.send(&unrelated)?;
        let mut scratch = [0; 1024];
        assert!(socket::Socket::read_fd(&fd, &mut scratch, Duration::from_millis(5))?.is_none());
        let outgoing = [
            [0, 0, 8, 0, 0, 0, 0, 0].as_slice(),
            &wire::frame(0x70, REAL, PEER, &wire::PAIR_RESPONSE),
        ]
        .concat();
        for frame in [packet(), outgoing] {
            tx.send(&frame)?;
            let n =
                socket::Socket::read_fd(&fd, &mut scratch, Duration::from_millis(100))?.unwrap();
            assert_eq!(&scratch[..n], &frame);
        }
        let reader = Reader {
            fd: fd.try_clone()?,
            start: Instant::now(),
            mac: REAL,
            limit: 4096,
            summary: batch().summary,
        };
        // Exercise a real blocked socket while the deadline fires.
        let timed = Reader {
            fd: fd.try_clone()?,
            start: Instant::now(),
            mac: REAL,
            limit: 4096,
            summary: Summary {
                independent: true,
                channel: 1,
                ..Default::default()
            },
        };
        let (_running, signal) = mpsc::channel();
        let expired = AtomicBool::new(false);
        thread::scope(|scope| {
            let worker = scope.spawn(|| timed.read(signal, Some(&expired)));
            thread::sleep(Duration::from_millis(5));
            expired.store(true, Ordering::Release);
            let result = worker.join().unwrap();
            assert!(result.error.is_none() && result.summary.observer_limit);
        });
        // A disconnect can finish a trial before the worker is scheduled.
        let (done, stop) = mpsc::channel();
        tx.send(&packet())?;
        tx.send(&packet())?;
        drop(done);
        assert_eq!(reader.read(stop, None).summary.records, 2);
        let reader = Reader {
            fd,
            start: Instant::now(),
            mac: REAL,
            limit: 80,
            summary: batch().summary,
        };
        tx.send(&packet())?;
        let (_done, stop) = mpsc::channel();
        let result = reader.read(stop, None);
        assert!(result.summary.limited);
        assert_eq!(result.summary.records, 1);
        assert!(result.bytes.len() <= 80);
        Ok(())
    }
}
