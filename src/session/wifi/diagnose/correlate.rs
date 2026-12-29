// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Match only scrubbed headers, within one observed setup. The correlation
//! is descriptive. A time match never changes protocol state or a verdict.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Confirmation(Confirmation),
    Command(SetupCommand, u16),
    Received {
        sequence: u16,
        tid: u8,
        rejection: Option<ccmp::OpenError>,
    },
}
impl Kind {
    fn matches(self, f: air::Frame<'_>) -> bool {
        let h = f.header();
        if h.len() < 24 || h[4] & 1 != 0 {
            return false;
        }
        let seq = u16::from_le_bytes([h[22], h[23]]) >> 4;
        match self {
            // Some drivers append four bytes to their monitor TX copy.
            // Only the normal parser can credit an actual status.
            Self::Confirmation(_) => {
                !f.to_ap() && h[0] == 0x70 && h[1] & 0x43 == 0 && matches!(f.mac_bytes(), 28 | 32)
            }
            Self::Command(_, n) => {
                !f.to_ap()
                    && h[0] == 0x88
                    && h[1] & 0x43 == 0x42
                    && seq == n
                    && h[24] & 15 == COMMAND_TID
            }
            Self::Received { sequence, tid, .. } => {
                f.to_ap() && uplink(h) && seq == sequence && h[24] & 15 == tid
            }
        }
    }
    fn same(self, other: Self) -> bool {
        match (self, other) {
            (Self::Confirmation(_), Self::Confirmation(_)) => true,
            (Self::Command(_, a), Self::Command(_, b)) => a == b,
            (
                Self::Received {
                    sequence: a,
                    tid: t,
                    ..
                },
                Self::Received {
                    sequence: b,
                    tid: u,
                    ..
                },
            ) => a == b && t == u,
            _ => false,
        }
    }
}

fn uplink(h: &[u8]) -> bool {
    h[0] == 0x88 && h[1] & 0x43 == 0x41
}

#[derive(Debug, Serialize, Deserialize)]
struct Copy {
    offset_us: i64,
    sequence: u16,
    retry: bool,
    tx: Option<(bool, Option<u8>)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Match {
    at_us: u64,
    kind: Kind,
    local: Option<Copy>,
    observer: Option<Copy>,
    // Timing candidates only. ACK has no source or sequence number.
    ack_after_air_us: Option<u64>,
    next_uplink_us: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::session::wifi) struct Delivery {
    start_us: u64,
    end_us: u64,
    observer_coverage: bool,
    polls: u32,
    protected: u32,
    local_protected: Option<u32>,
    xax_polls: Option<u32>,
    xax_protected: Option<u64>,
    fresh: Option<u64>,
    zero_packet_numbers: Option<u64>,
    connected: Option<bool>,
    frames: Vec<Match>,
}

impl Delivery {
    fn missing(&self) -> usize {
        if !self.observer_coverage {
            return 0;
        }
        self.frames
            .iter()
            .filter(|m| !matches!(m.kind, Kind::Received { .. }) && m.observer.is_none())
            .count()
    }
    pub fn show(&self, verbose: bool) {
        if verbose {
            println!(
                "  Header timing candidates in µs from setup +{}. ACKs and subsequent uplinks are unconfirmed.",
                self.start_us
            );
            for m in &self.frames {
                println!(
                    "    +{} µs  {:?}  local {:?}  independent {:?}  ACK after air {:?}  next uplink {:?}",
                    m.at_us, m.kind, m.local, m.observer, m.ack_after_air_us, m.next_uplink_us
                );
            }
        }
        if self.zero_packet_numbers.is_some_and(|n| n > 0) {
            println!(
                "  Xax rejected a zero packet number. Fresh protected frames during this setup  {}.",
                self.fresh.unwrap_or_default()
            );
        }
        if let Some(frame) = self
            .frames
            .iter()
            .find(|m| matches!(m.kind, Kind::Confirmation(_)))
            && let Some(candidate) = &frame.observer
        {
            println!(
                "  Independent encryption reply candidate  {:+} µs from submission. ACK timing alone cannot establish delivery.",
                candidate.offset_us
            );
        }
        if !self.observer_coverage {
            if verbose {
                println!("  Independent coverage insufficient for missing-frame conclusions.");
            }
            return;
        }
        println!(
            "  During setup the observer saw {} polls and {} protected uplinks. Local protected uplinks  {}.",
            self.polls,
            self.protected,
            self.local_protected
                .map_or_else(|| "unknown".to_owned(), |n| n.to_string())
        );
        if self.missing() > 0 {
            println!(
                "  {} accepted submissions have no matching independent header. Capture loss remains possible.",
                self.missing()
            );
        }
        if self.connected == Some(false) {
            if self.protected > 0 && self.xax_protected == Some(0) {
                println!(
                    "  Protected uplinks reached the observer but none reached Xax validation. Check local monitor reception and filtering."
                );
            }
            if self.xax_polls == Some(0) {
                if self.polls > 0 {
                    println!(
                        "  The observer recorded polls. Xax accepted no new polls during protected setup."
                    );
                } else {
                    println!(
                        "  The observer recorded no further polls after reply submission. Xax accepted no new polls."
                    );
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Trial {
    phases: Vec<Phase>,
    count: usize,
    overflow: bool,
}
struct Phase {
    start: u64,
    end: Option<u64>,
    reassociated: Option<u64>,
    frames: Vec<(u64, Kind)>,
    outcome: Option<(bool, timing::ProtectedSetup)>,
}

impl Trial {
    pub fn observe(&mut self, us: u64, e: &Evidence) {
        if matches!(e, Evidence::Begin { .. }) {
            *self = Self::default();
            return;
        }
        if matches!(e, Evidence::Overflow { .. }) {
            self.overflow = true
        }
        if matches!(
            e,
            Evidence::Step {
                step: Step::Association
            }
        ) {
            if let Some(p) = self.phases.last_mut() {
                p.end.get_or_insert(us);
                p.reassociated.get_or_insert(us);
            }
            return;
        }
        if matches!(
            e,
            Evidence::EncryptionReply {
                submitted: true,
                ..
            }
        ) && self.phases.last().is_none_or(|p| p.end.is_some())
        {
            if self.phases.len() >= 16 {
                self.overflow = true;
                return;
            }
            self.phases.push(Phase {
                start: us,
                end: None,
                reassociated: None,
                frames: Vec::new(),
                outcome: None,
            });
        }
        let Some(p) = self.phases.last_mut().filter(|p| p.end.is_none()) else {
            return;
        };
        let kind = match *e {
            Evidence::EncryptionReply {
                attempt,
                submitted: true,
            } => Kind::Confirmation(attempt),
            Evidence::SetupTx {
                command,
                sequence,
                submitted: true,
                ..
            } => Kind::Command(command, sequence),
            Evidence::ProtectedFrame {
                sequence,
                tid,
                rejection,
                ..
            } => Kind::Received {
                sequence,
                tid,
                rejection,
            },
            Evidence::ProtectedSetup {
                connected,
                counters,
            } => {
                p.outcome = Some((connected, counters));
                p.end = Some(us);
                return;
            }
            _ => return,
        };
        if self.count >= 128 {
            self.overflow = true;
            return;
        }
        p.frames.push((us, kind));
        self.count += 1;
    }

    pub fn compare(
        &self,
        local: Option<&air::Batch>,
        observer: Option<&air::Batch>,
        end: u64,
        stopped: bool,
    ) -> Vec<Delivery> {
        let ambiguous = [local, observer]
            .into_iter()
            .flatten()
            .any(|b| b.summary.multiple_peers);
        let local = local.filter(|_| !ambiguous);
        let observer = observer.filter(|_| !ambiguous);
        self.phases
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let until = self.phases.get(i + 1).map_or(end, |p| p.start);
                p.compare(
                    local,
                    observer,
                    p.reassociated.unwrap_or(until).min(until),
                    !self.overflow && !stopped,
                )
            })
            .collect()
    }
}

impl Phase {
    fn compare(
        &self,
        local: Option<&air::Batch>,
        observer: Option<&air::Batch>,
        limit: u64,
        complete: bool,
    ) -> Delivery {
        let end = self.end.unwrap_or(limit);
        let mut data = Delivery {
            start_us: self.start,
            end_us: end,
            observer_coverage: false,
            polls: 0,
            protected: 0,
            local_protected: local.map(|_| 0),
            xax_polls: self
                .outcome
                .map(|(_, c)| c.polls.saturating_add(c.repeated_polls)),
            xax_protected: self
                .outcome
                .map(|(_, c)| c.authenticated.saturating_add(c.invalid)),
            fresh: self.outcome.map(|(_, c)| c.fresh),
            zero_packet_numbers: self.outcome.map(|(_, c)| c.zero_packet_numbers),
            connected: self.outcome.map(|(connected, _)| connected),
            frames: self
                .frames
                .iter()
                .map(|&(at_us, kind)| Match {
                    at_us,
                    kind,
                    local: None,
                    observer: None,
                    ack_after_air_us: None,
                    next_uplink_us: None,
                })
                .collect(),
        };
        for (independent, batch) in [(false, local), (true, observer)] {
            let Some(batch) = batch else { continue };
            let s = &batch.summary;
            let mut witness = [false, false];
            for f in batch
                .frames()
                .filter(|f| f.us >= self.start.saturating_sub(100_000) && f.us < limit)
            {
                let h = f.header();
                let up = f.to_ap();
                if f.us >= self.start && f.us <= end && up {
                    if independent {
                        data.polls += u32::from(h[0] == 0xc8);
                        data.protected += u32::from(uplink(h));
                    } else {
                        *data.local_protected.get_or_insert(0) += u32::from(uplink(h))
                    }
                }
                // A silent pad after confirmation can still have sent
                // the preceding request. Require traffic in both directions
                // and a downlink during setup before inferring a gap.
                if f.us <= end && h.len() >= 24 && (up || f.us >= self.start) {
                    witness[usize::from(up)] = true
                }
                if f.us < self.start.saturating_sub(2000) {
                    continue;
                }
                for (i, m) in data.frames.iter_mut().enumerate() {
                    let rx = matches!(m.kind, Kind::Received { .. });
                    if independent
                        && !rx
                        && let Some(air) = &m.observer
                    {
                        let seen = m.at_us.saturating_add_signed(air.offset_us);
                        if up && h[0] == 0xd4 && f.us >= seen && f.us - seen <= 2000 {
                            m.ack_after_air_us.get_or_insert(f.us - seen);
                        }
                        if up && uplink(h) && f.us >= seen && f.us <= end {
                            m.next_uplink_us.get_or_insert(f.us - seen);
                        }
                    }
                    let slot = if independent {
                        &mut m.observer
                    } else {
                        &mut m.local
                    };
                    if slot.is_some() || !m.kind.matches(f) {
                        continue;
                    }
                    // Submission is recorded just after send(). A kernel
                    // timestamp may lead it. A local TX copy can arrive
                    // over a second late. Retire each candidate on reuse.
                    let lead = if rx { 100_000 } else { 2_000 };
                    let lag = if rx {
                        10_000
                    } else if independent {
                        250_000
                    } else {
                        2_000_000
                    };
                    if f.us < m.at_us.saturating_sub(lead)
                        || f.us > m.at_us.saturating_add(lag)
                        || self.frames[i + 1..].iter().any(|&(at, k)| {
                            m.kind.same(k) && f.us >= at.saturating_sub(lead).max(m.at_us)
                        })
                    {
                        continue;
                    }
                    *slot = Some(Copy {
                        offset_us: f.us as i64 - m.at_us as i64,
                        sequence: u16::from_le_bytes([h[22], h[23]]) >> 4,
                        retry: h[1] & 8 != 0,
                        tx: f.tx(),
                    });
                }
            }
            if independent {
                data.observer_coverage = complete
                    && self.outcome.is_some()
                    && batch.error.is_none()
                    && !s.limited
                    && !s.observer_limit
                    && s.drops == Some(0)
                    && s.omitted == 0
                    && s.start_us.is_some_and(|t| t <= self.start)
                    && s.end_us.is_some_and(|t| t >= end)
                    && witness == [true, true];
            }
        }
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AP: Mac = [0x62, 0x99, 0x77, 0x42, 0x43, 0x55];
    const PAD: Mac = [0x6a, 0xbb, 0xcc, 0x17, 0x99, 0xaa];
    fn packet(ctrl: u16, up: bool, seq: u16, tx: bool) -> Vec<u8> {
        let mut packet = if tx {
            vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 3]
        } else {
            vec![0, 0, 8, 0, 0, 0, 0, 0]
        };
        let (src, dst) = if up { (PAD, AP) } else { (AP, PAD) };
        let mut h = wire::header(ctrl, src, dst);
        h[16..22].copy_from_slice(&AP);
        h[22..24].copy_from_slice(&(seq << 4).to_le_bytes());
        if ctrl == 0xd4 {
            packet.extend(&h[..10]);
            return packet;
        }
        packet.extend(h);
        if ctrl == 0x70 {
            packet.extend(wire::ENCRYPT_CONFIRM);
            if tx {
                packet.extend([0; 4])
            }
        } else {
            packet.extend([6, 0]);
            packet.extend(b"secret controller content");
        }
        packet
    }

    fn batch(observer: bool, packets: Vec<(u64, Vec<u8>)>) -> air::Batch {
        air::Batch::synthetic(
            air::Summary {
                independent: observer,
                channel: 1,
                start_us: Some(0),
                end_us: Some(2_100_000),
                drops: Some(0),
                ..Default::default()
            },
            AP,
            packets,
        )
    }

    fn setup() -> Trial {
        let mut t = Trial::default();
        t.observe(
            10_000,
            &Evidence::EncryptionReply {
                attempt: Confirmation::Initial,
                submitted: true,
            },
        );
        t.observe(
            18_000,
            &Evidence::SetupTx {
                command: SetupCommand::Identify,
                sequence: 82,
                submitted: true,
                errno: None,
            },
        );
        t.observe(
            999_000,
            &Evidence::ProtectedSetup {
                connected: false,
                counters: Default::default(),
            },
        );
        t
    }

    #[test]
    fn late_padded_tx_copy_air_reception_and_failed_delivery_are_separate() {
        let t = setup();
        let local = batch(
            false,
            vec![
                (18_006, packet(0x4288, false, 82, true)),
                (1_277_000, packet(0x70, false, 51, true)),
            ],
        );
        let mut other = batch(
            true,
            vec![
                (10_040, packet(0x70, false, 51, false)),
                (10_070, packet(0xd4, true, 0, false)),
                (17_500, packet(0x11c8, true, 83, false)),
                (18_002, packet(0x4288, false, 81, false)),
                (19_100, packet(0x4188, true, 91, false)),
            ],
        );
        let result = t.compare(Some(&local), Some(&other), 2_000_000, false);
        let d = &result[0];
        assert!(d.observer_coverage);
        assert_eq!(d.missing(), 1);
        assert_eq!(d.frames[0].local.as_ref().unwrap().offset_us, 1_267_000);
        assert_eq!(
            d.frames[0].local.as_ref().unwrap().tx,
            Some((true, Some(3)))
        );
        assert_eq!(d.frames[0].observer.as_ref().unwrap().offset_us, 40);
        assert_eq!(d.frames[0].ack_after_air_us, Some(30));
        assert_eq!(d.frames[0].next_uplink_us, Some(9060));
        assert!(d.frames[1].observer.is_none());
        assert_eq!(d.frames[1].local.as_ref().unwrap().sequence, 82);
        assert_eq!((d.polls, d.protected, d.xax_protected), (1, 1, Some(0)));
        let json = serde_json::to_string(&Evidence::Delivery {
            details: Box::new(result.into_iter().next().unwrap()),
        })
        .unwrap();
        assert!(
            !json.contains("secret")
                && !json.contains("99:77")
                && !json.contains("packet_number\":")
        );
        assert!(serde_json::from_str::<Evidence>(&json).is_ok());
        assert_eq!(
            t.compare(None, Some(&other), 2_000_000, true)[0].missing(),
            0
        );
        other.summary.drops = Some(1);
        assert_eq!(
            t.compare(None, Some(&other), 2_000_000, false)[0].missing(),
            0
        );
        other.summary.drops = Some(0);
        other.summary.multiple_peers = true;
        assert!(!t.compare(None, Some(&other), 2_000_000, false)[0].observer_coverage);
    }

    #[test]
    fn missing_observer_and_reassociation_never_supply_tx_evidence() {
        let mut t = setup();
        t.observe(
            1_001_000,
            &Evidence::Step {
                step: Step::Association,
            },
        );
        t.observe(
            1_005_000,
            &Evidence::EncryptionReply {
                attempt: Confirmation::Initial,
                submitted: true,
            },
        );
        let local = batch(
            false,
            vec![
                (1_002_000, packet(0x70, false, 2, true)),
                (1_005_040, packet(0x70, false, 3, true)),
            ],
        );
        let result = t.compare(Some(&local), None, 2_000_000, false);
        assert_eq!(result.len(), 2);
        assert!(result[0].frames[0].local.is_none());
        assert_eq!(result[0].missing(), 0);
        assert_eq!(result[1].frames[0].local.as_ref().unwrap().sequence, 3);
    }
}
