// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Observations for guided trials only. A rejected monitor copy never
//! becomes a protocol ACK, cancels a retry or changes a delivery counter.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(in crate::session::wifi) struct MonitorCopy {
    pub(super) reply: ReplyKind,
    sequence: u16,
    layout_accepted: bool,
    extra_bytes: usize,
    all_zero: bool,
    ack: bool,
    retries: Option<u8>,
    rate_500kbps: Option<u8>,
}

impl MonitorCopy {
    // Only called for TxCopy, after the normal parser rejected the MPDU.
    // Keep the original radiotap layout check separate from the body check.
    // A reconstructed PCAP cannot tell us either of these details later.
    pub fn inspect(
        data: &[u8],
        ap: Mac,
        target: Mac,
        layout: hardware::MonitorLayout,
    ) -> Option<Self> {
        let &[0, _, lo, hi] = data.first_chunk()? else {
            return None;
        };
        let (rt, mpdu) = data.split_at_checked(u16::from_le_bytes([lo, hi]).into())?;
        let (header, body) = mpdu.split_first_chunk::<24>()?;
        if !matches!(header[0], 0x10 | 0x30 | 0x70)
            || header[1] & 0xc7 != 0
            || header[22] & 15 != 0
            || target == ap
            || target[0] & 1 != 0
            || target == [0; 6]
            || header[4..10] != target
            || header[10..16] != ap
            || header[16..22] != ap
        {
            return None;
        }
        let meta = frames::radiotap(rt).ok()?;
        let (ack, retries) = meta.tx?;
        let body = if meta.flags & 0x10 != 0 {
            body.split_last_chunk::<4>()?.0
        } else {
            body
        };
        let (reply, tail) = match header[0] {
            0x10 | 0x30 => (
                ReplyKind::Association,
                body.strip_prefix(&wire::ASSOC_RESPONSE)?,
            ),
            0x70 if body.starts_with(&wire::PAIR_RESPONSE) => {
                (ReplyKind::Pairing, &body[wire::PAIR_RESPONSE.len()..])
            }
            0x70 => (
                ReplyKind::Encryption,
                body.strip_prefix(&wire::ENCRYPT_CONFIRM)?,
            ),
            _ => return None,
        };
        Some(Self {
            reply,
            sequence: u16::from_le_bytes([header[22], header[23]]) >> 4,
            layout_accepted: frames::accepts_tx_layout(rt, layout),
            extra_bytes: tail.len(),
            all_zero: !tail.is_empty() && tail.iter().all(|&b| b == 0),
            ack,
            retries,
            rate_500kbps: meta.rate.filter(|&rate| rate != 0),
        })
    }

    pub(super) fn show(&self) {
        let outcome = if self.ack { "positive" } else { "negative" };
        let tail = match (self.extra_bytes, self.all_zero) {
            (0, _) => "exact length".to_owned(),
            (n, true) => format!("{n} extra zero bytes"),
            (n, false) => format!("{n} extra bytes, some nonzero"),
        };
        let layout = if self.layout_accepted {
            ""
        } else {
            ", unsupported radiotap layout"
        };
        let reply = match self.reply {
            ReplyKind::Pairing => "pairing",
            ReplyKind::Association => "association",
            ReplyKind::Encryption => "encryption",
            ReplyKind::Identify => "Identify",
        };
        println!(
            "  Unmatched {reply} reply on monitor, sequence {}, {outcome} TX report, {tail}{layout}.",
            self.sequence
        );
    }
}

impl ccmp::OpenError {
    pub(super) fn description(self) -> &'static str {
        match self {
            Self::ShortHeader => "incomplete CCMP header",
            Self::ReservedByte => "nonzero reserved byte in CCMP header",
            Self::KeyControl => "unexpected CCMP key ID or control bits",
            Self::ShortTag => "missing or short CCMP tag",
            Self::ZeroPacketNumber => "zero CCMP packet number",
            Self::EmptyPayload => "empty protected payload",
            Self::ProviderSetup => "CCMP provider initialization failed",
            Self::VerificationFailed => "CCMP verification failed",
            Self::UnexpectedLength => "unexpected length from CCMP provider",
        }
    }
}

impl timing::ProtectedSetup {
    pub(in crate::session::wifi) fn frame(
        &mut self,
        header: &[u8; 26],
        body_bytes: usize,
        signal: Option<i8>,
        rejection: Option<ccmp::OpenError>,
    ) {
        let (count, kind) = if let Some(reason) = rejection {
            self.first_rejection.get_or_insert(reason);
            self.zero_packet_numbers += u64::from(reason == ccmp::OpenError::ZeroPacketNumber);
            self.verification_failures += u64::from(reason == ccmp::OpenError::VerificationFailed);
            (&mut self.invalid, SetupRx::InvalidProtected)
        } else {
            (&mut self.authenticated, SetupRx::Authenticated)
        };
        // Preserve the first few successes and failures independently.
        // Everything here is from the 802.11 header or the validation result.
        if *count < 4 {
            mark(Evidence::ProtectedFrame {
                sequence: u16::from_le_bytes([header[22], header[23]]) >> 4,
                tid: header[24] & 15,
                retry: header[1] & 8 != 0,
                signal_dbm: signal,
                body_bytes,
                rejection,
            });
        }
        Self::receive(count, kind, signal);
    }
}

// Reduce timestamped events outside the receive loop. A driver can return
// its TX copy after encrypted input has already started. Keep it visible,
// without assigning the copy to a specific attempt or crediting an ACK.
#[derive(Default)]
pub(super) struct SetupTimeline {
    submitted: Option<u64>,
    finished: bool,
    monitor: Option<(u64, MonitorCopy, bool)>,
    rejected: Option<u64>,
    pub(super) fresh: Option<u64>,
    discovery: Option<u64>,
    input: Option<u64>,
}

impl SetupTimeline {
    pub(super) fn observe(&mut self, us: u64, event: &Evidence) {
        if let Evidence::EncryptionReply {
            submitted: true, ..
        } = event
        {
            self.submitted.get_or_insert(us);
        }
        let Some(elapsed) = self.submitted.and_then(|t| us.checked_sub(t)) else {
            return;
        };
        match event {
            Evidence::UnmatchedTx { copy } if copy.reply == ReplyKind::Encryption => {
                self.monitor.get_or_insert((elapsed, *copy, self.finished));
            }
            Evidence::ProtectedSetup { .. } => self.finished = true,
            Evidence::FirstRx {
                kind: SetupRx::InvalidProtected,
                ..
            } => {
                self.rejected.get_or_insert(elapsed);
            }
            Evidence::FirstRx {
                kind: SetupRx::Fresh,
                ..
            } => {
                self.fresh.get_or_insert(elapsed);
            }
            Evidence::Step {
                step: Step::ProtectedMetadata | Step::ProtectedCapabilities,
            } => {
                self.discovery.get_or_insert(elapsed);
            }
            Evidence::Step { step: Step::Input } => {
                self.input.get_or_insert(elapsed);
            }
            _ => (),
        }
    }

    pub(super) fn show(&self, verbose: bool) {
        if !verbose && let Some((_, copy, _)) = self.monitor {
            copy.show();
        }
        let mut times = [
            self.monitor.map(|(us, _, late)| {
                (
                    us,
                    if late {
                        "Unmatched TX copy after setup ended"
                    } else {
                        "Unmatched TX copy"
                    },
                )
            }),
            self.rejected
                .map(|us| (us, "First rejected protected frame")),
            self.fresh.map(|us| (us, "First fresh protected data")),
            self.discovery.map(|us| (us, "Protected discovery")),
            self.input.map(|us| (us, "First input")),
        ];
        if times.iter().any(Option::is_some) {
            times.sort_by_key(|entry| entry.map(|(us, _)| us));
            println!("  Time from first encryption reply submission");
            for (us, label) in times.into_iter().flatten() {
                println!("    {:>8.1} ms  {label}", us as f64 / 1000.);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hardware::MonitorLayout::{Extended, Reference};

    const AP: Mac = [0x62, 1, 2, 3, 4, 5];
    const PEER: Mac = [0x7e, 2, 3, 4, 5, 6];

    #[test]
    fn repeated_management_reports_cannot_hide_encryption_evidence_or_leak_the_tail()
    -> io::Result<()> {
        let copy = |kind, body: &[u8]| {
            let mut bytes = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
            bytes.extend(wire::frame(kind, AP, PEER, body));
            bytes.extend(b"private-trailer");
            MonitorCopy::inspect(&bytes, AP, PEER, Reference).unwrap()
        };
        let association = copy(0x10, &wire::ASSOC_RESPONSE);
        let encryption = copy(0x70, &wire::ENCRYPT_CONFIRM);
        let events = super::super::tests::events(|| {
            for copy in [association, encryption] {
                for _ in 0..20 {
                    mark(Evidence::UnmatchedTx { copy });
                }
            }
            step(Step::Association);
            mark(Evidence::UnmatchedTx { copy: encryption });
            Ok(())
        })?;
        let text = serde_json::to_string(&events)?;
        assert_eq!(text.matches("\"reply\":\"encryption\"").count(), 9);
        assert_eq!(text.matches("\"reply\":\"association\"").count(), 8);
        for secret in ["private", "trailer", "98,1,2,3,4,5", "126,2,3,4,5,6"] {
            assert!(!text.contains(secret));
        }
        Ok(())
    }

    #[test]
    fn late_report_is_visible_only_for_the_current_association() {
        let mut assessment = evidence::Assessment::new(Goal::Saved, Variant::Baseline, 0);
        let association = Evidence::Step {
            step: Step::Association,
        };
        let mut bytes = vec![0, 0, 11, 0, 0, 128, 2, 0, 0, 0, 0];
        bytes.extend(wire::frame(0x70, AP, PEER, &wire::ENCRYPT_CONFIRM));
        bytes.extend([0; 4]);
        let event = Evidence::UnmatchedTx {
            copy: MonitorCopy::inspect(&bytes, AP, PEER, Reference).unwrap(),
        };
        assessment.observe(1, &association);
        assessment.observe(2, &event);
        assert!(assessment.timeline.monitor.is_none());
        for (at, attempt) in [
            (100, Confirmation::Initial),
            (120, Confirmation::RepeatedRequest),
        ] {
            assessment.observe(
                at,
                &Evidence::EncryptionReply {
                    attempt,
                    submitted: true,
                },
            );
        }
        assessment.observe(
            150,
            &Evidence::FirstRx {
                kind: SetupRx::Fresh,
                signal_dbm: None,
            },
        );
        assessment.observe(
            160,
            &Evidence::ProtectedSetup {
                connected: true,
                counters: timing::ProtectedSetup::default(),
            },
        );
        assessment.observe(200, &event);
        assert_eq!(assessment.timeline.fresh, Some(50));
        assert!(matches!(assessment.timeline.monitor, Some((100, _, true))));
        assert_eq!((assessment.ack, assessment.negative), (0, 0));
        assert!(assessment.protected.unwrap().1.first_ack.is_none());
        assessment.observe(300, &association);
        assessment.observe(301, &event);
        assert!(assessment.timeline.monitor.is_none());
        assert!(assessment.timeline.fresh.is_none());
    }

    #[test]
    fn distinguishes_padding_from_an_unsupported_monitor_layout() {
        for (kind, reply, body, extra) in [
            (0x70, ReplyKind::Encryption, &wire::ENCRYPT_CONFIRM[..], 4),
            (0x10, ReplyKind::Association, &wire::ASSOC_RESPONSE[..], 6),
            (0x70, ReplyKind::Pairing, &wire::PAIR_RESPONSE[..], 5),
        ] {
            let mut bytes = vec![0, 0, 13, 0, 4, 0x80, 2, 0, 12, 0, 0, 0, 2];
            bytes.extend(wire::frame(kind, AP, PEER, body));
            bytes[13 + 22] = 0x20;
            bytes.extend(vec![0; extra]);
            assert!(matches!(
                frames::parse(&mut bytes, AP, Reference),
                Err(frames::Rejection::TxCopy)
            ));
            let copy = MonitorCopy::inspect(&bytes, AP, PEER, Reference).unwrap();
            assert_eq!(copy.reply, reply);
            assert_eq!((copy.sequence, copy.extra_bytes), (2, extra));
            assert_eq!((copy.rate_500kbps, copy.retries), (Some(12), Some(2)));
            assert!(copy.ack && copy.all_zero && copy.layout_accepted);
            *bytes.last_mut().unwrap() = 0xaa;
            bytes[10] = 1;
            let copy = MonitorCopy::inspect(&bytes, AP, PEER, Reference).unwrap();
            assert!(!copy.ack && !copy.all_zero);
        }

        // A declared FCS must never count as extra bytes.
        let mut bytes = vec![0, 0, 13, 0, 2, 0x80, 2, 0, 0x10, 0, 0, 0, 0];
        bytes.extend(wire::frame(0x70, AP, PEER, &wire::ENCRYPT_CONFIRM));
        bytes.extend([1, 2, 3, 4]);
        assert!(matches!(
            frames::parse(&mut bytes, AP, Reference),
            Err(frames::Rejection::TxCopy)
        ));
        let copy = MonitorCopy::inspect(&bytes, AP, PEER, Reference).unwrap();
        assert!(!copy.layout_accepted);
        assert_eq!(copy.extra_bytes, 0);
        assert!(frames::parse(&mut bytes, AP, Extended).is_ok());

        for i in 0..bytes.len() {
            assert!(MonitorCopy::inspect(&bytes[..i], AP, PEER, Reference).is_none());
        }
        // Bad FCS, NOACK, protected, wrong target/source/BSSID, fragment,
        // unrelated management body. None can provide reply evidence.
        for (idx, mask) in [
            (8, 0x40),
            (10, 8),
            (14, 0x40),
            (17, 2),
            (23, 2),
            (29, 2),
            (35, 1),
            (37, 1),
        ] {
            let mut bad = bytes.clone();
            bad[idx] ^= mask;
            assert!(MonitorCopy::inspect(&bad, AP, PEER, Reference).is_none());
        }
    }
}
