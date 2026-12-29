// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Accept only Xbox traffic addressed to the temporary local BSSID.
//! Linux supplies a variable-length radiotap header, sometimes with FCS and
//! alignment padding. No radio-specific receive descriptor reaches Session.
use super::hardware::MonitorLayout;
use crate::wire::Mac;

// Each ignored frame has a single first reason. No addresses, payloads or
// controller identifiers are needed to count these at the socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Rejection {
    Radiotap,
    BadFcs,
    TxFlags,
    TxCopy,
    ShortFrame,
    Address,
    FrameControl,
    Unsupported,
    PollLength,
    Aggregated,
    Padding,
    OldChannel,
    UnknownPeer,
    RepeatPoll,
    RepeatSetup,
    NoKey,
    InvalidProtected,
    UnexpectedClear,
}

impl Rejection {
    pub const ALL: [(Self, &'static str); 18] = [
        (Self::Radiotap, "invalid radiotap"),
        (Self::BadFcs, "bad FCS"),
        (Self::TxFlags, "ambiguous or non-delivery TX flags"),
        (Self::TxCopy, "unrecognized TX copy"),
        (Self::ShortFrame, "short frame"),
        (Self::Address, "address mismatch"),
        (Self::FrameControl, "fragment or HT control"),
        (Self::Unsupported, "unsupported frame"),
        (Self::PollLength, "invalid poll length"),
        (Self::Aggregated, "aggregated data"),
        (Self::Padding, "missing data padding"),
        (Self::OldChannel, "different channel"),
        (Self::UnknownPeer, "data or poll without a peer"),
        (Self::RepeatPoll, "duplicate poll"),
        (Self::RepeatSetup, "duplicate setup data"),
        (Self::NoKey, "protected data before key"),
        (Self::InvalidProtected, "invalid protected data"),
        (Self::UnexpectedClear, "clear data after key"),
    ];
}

pub(super) struct Incoming<'a> {
    pub peer: Mac,
    pub signal: Option<i8>,
    pub mhz: Option<u16>,
    pub kind: Kind<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PairingTx {
    pub sequence: u16,
    pub rate_500kbps: Option<u8>,
    pub retries: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Pairing(PairingTx),
    Association,
    Reassociation,
    Encryption,
    PaddedEncryptionFailure,
    Metadata { sequence: u16, request: u8 },
    Playback { sequence: u16, len: usize },
}

pub(super) enum Kind<'a> {
    Sent(Reply, bool),
    Pair {
        sequence: u16,
        retry: bool,
    },
    Associate {
        power_on: bool,
    },
    Reassociate,
    Probe,
    Disconnect,
    Confirm,
    Poll {
        tid: u8,
        seq: u16,
        retry: bool,
        more_data: bool,
    },
    Data(&'a [u8; 26], &'a mut [u8]),
}

// PHY metadata is optional and never affects protocol acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CaptureRate {
    Basic(u8), // 500 kb/s units
    Ht {
        index: u8,
        bandwidth: Option<u8>,
        short_gi: Option<bool>,
    },
    Unknown,
}

fn capture_rate<'a>(
    bits: u32,
    rate: Option<u8>,
    mut take: impl FnMut(usize, usize) -> Result<&'a [u8], Rejection>,
) -> CaptureRate {
    // TX flags, XChannel, VHT, HE, HE-MU and unsupported higher fields.
    if bits & ((1 << 15) | (1 << 18) | (1 << 21) | (0x3f << 23)) != 0 {
        return CaptureRate::Unknown;
    }
    if bits & (1 << 19) == 0 {
        return match rate {
            Some(r @ 1..=127) => CaptureRate::Basic(r),
            _ => CaptureRate::Unknown,
        };
    }
    if rate.is_some() {
        return CaptureRate::Unknown;
    }
    for bit in 6..=17 {
        if bits & (1 << bit) != 0 {
            let size = if matches!(bit, 7..=9 | 14) { 2 } else { 1 };
            if take(size, size).is_err() {
                return CaptureRate::Unknown;
            }
        }
    }
    let Ok(&[known, flags, index]) = take(1, 3) else {
        return CaptureRate::Unknown;
    };
    if known & 2 == 0 || index > 76 {
        return CaptureRate::Unknown;
    }
    CaptureRate::Ht {
        index,
        bandwidth: (known & 1 != 0).then_some(flags & 3),
        short_gi: (known & 4 != 0).then_some(flags & 4 != 0),
    }
}

pub(super) struct Radiotap {
    pub flags: u8,
    pub signal: Option<i8>,
    pub mhz: Option<u16>,
    #[cfg(test)]
    pub tsft: Option<u64>,
    pub capture_rate: CaptureRate,
    pub rate: Option<u8>,
    pub tx: Option<(bool, Option<u8>)>,
}

pub(super) fn radiotap(rt: &[u8]) -> Result<Radiotap, Rejection> {
    parse_radio::<{ cfg!(test) }>(rt)
}

pub(super) fn capture_metadata(rt: &[u8]) -> Result<Radiotap, Rejection> {
    parse_radio::<true>(rt)
}

fn parse_radio<const RATES: bool>(rt: &[u8]) -> Result<Radiotap, Rejection> {
    let bits = u32::from_le_bytes(rt.get(4..8).ok_or(Rejection::Radiotap)?.try_into().unwrap());
    let mut end = 8usize;
    let mut extended_fields = false;
    let mut extra_rate = false;
    while rt[end - 1] & 128 != 0 {
        let word = u32::from_le_bytes(
            rt.get(end..end + 4)
                .ok_or(Rejection::Radiotap)?
                .try_into()
                .unwrap(),
        );
        extended_fields |= word & 0x7fff_ffff != 0;
        if RATES {
            // Per-antenna signal/antenna fields in later namespaces are
            // common. Do not guess if they also supply another rate.
            extra_rate |= word & ((1 << 2) | (1 << 19) | (1 << 21) | (1 << 23)) != 0;
        }
        end += 4;
    }
    // Offsets are aligned relative to the beginning of radiotap, including
    // every presence word. Never read past it into the 802.11 header.
    let mut take = |alignment, size| {
        let start = end.next_multiple_of(alignment);
        end = start + size;
        rt.get(start..end).ok_or(Rejection::Radiotap)
    };
    #[cfg(test)]
    let mut tsft = None;
    if bits & 1 != 0 {
        let _timestamp = take(8, 8)?;
        #[cfg(test)]
        {
            tsft = Some(u64::from_le_bytes(_timestamp.try_into().unwrap()));
        }
    }
    let flags = if bits & 2 != 0 { take(1, 1)?[0] } else { 0 };
    if flags & 0x40 != 0 {
        return Err(Rejection::BadFcs);
    }
    let rate = if bits & 4 != 0 {
        Some(take(1, 1)?[0])
    } else {
        None
    };
    let mhz = if bits & 8 != 0 {
        let channel = take(2, 4)?;
        Some(u16::from_le_bytes([channel[0], channel[1]])).filter(|&f| f != 0)
    } else {
        None
    };
    if bits & 16 != 0 {
        take(2, 2)?; // FHSS
    }
    let signal = if bits & 32 != 0 {
        Some(take(1, 1)?[0] as i8).filter(|s| (-127..=-2).contains(s))
    } else {
        None
    };
    let tx = if bits & (1 << 15) != 0 {
        // A delivery report must have a single, unambiguous TX_FLAGS field.
        // Reject RX_FLAGS, namespace changes and additional field sets.
        if bits & 0x6000_4000 != 0 || extended_fields {
            return Err(Rejection::TxFlags);
        }
        // Noise, lock quality, attenuation, power, antenna and dB signal/noise.
        for bit in 6..=13 {
            if bits & (1 << bit) != 0 {
                let size = if (7..=9).contains(&bit) { 2 } else { 1 };
                take(size, size)?;
            }
        }
        let tx_flags = u16::from_le_bytes(take(2, 2)?.try_into().unwrap());
        // Only FAIL, CTS and RTS describe an ACK-capable status. NOACK,
        // NOSEQ and ORDER include our own outgoing injection requests.
        if tx_flags & !7 != 0 {
            return Err(Rejection::TxFlags);
        }
        if bits & (1 << 16) != 0 {
            take(1, 1)?; // RTS_RETRIES
        }
        let retries = if bits & (1 << 17) != 0 {
            Some(take(1, 1)?[0])
        } else {
            None
        };
        Some((tx_flags & 1 == 0, retries))
    } else {
        None
    };
    Ok(Radiotap {
        flags,
        signal,
        mhz,
        #[cfg(test)]
        tsft,
        capture_rate: if !RATES || extra_rate {
            CaptureRate::Unknown
        } else {
            capture_rate(bits, rate, take)
        },
        rate,
        tx,
    })
}

// Both monitor copies and nl80211 reports contain the transmitted MPDU.
// They supply different metadata, but must identify the same reply.
pub(super) fn tx_reply(mpdu: &[u8], mac: Mac, data_pad: bool) -> Option<(Mac, Reply)> {
    let (header, body) = mpdu.split_first_chunk::<24>()?;
    let peer: Mac = header[4..10].try_into().ok()?;
    if header[10..16] != mac
        || header[16..22] != mac
        || peer == mac
        || peer[0] & 1 != 0
        || peer == [0; 6]
    {
        return None;
    }
    let sequence = u16::from_le_bytes([header[22], header[23]]);
    let reply = match header[0] {
        0x70 if header[1] & 0xc7 == 0 && sequence & 15 == 0 => {
            if body == crate::wire::PAIR_RESPONSE {
                Reply::Pairing(PairingTx {
                    sequence: sequence >> 4,
                    rate_500kbps: None,
                    retries: None,
                })
            } else if body == crate::wire::ENCRYPT_CONFIRM {
                Reply::Encryption
            } else {
                return None;
            }
        }
        0x10 if body == crate::wire::ASSOC_RESPONSE => Reply::Association,
        0x30 if body == crate::wire::ASSOC_RESPONSE => Reply::Reassociation,
        // A large protected copy is only a candidate. The sender must
        // match it to an outstanding stereo submission on this link.
        0x88 if header[1] == 0x42
            && sequence & 15 == 0
            && mpdu.len() > 1500
            && body.starts_with(&[super::COMMAND_TID, 0]) =>
        {
            Reply::Playback {
                sequence,
                // DATAPAD aligns the 26-byte QoS header to four bytes.
                len: mpdu.len() - if data_pad { 2 } else { 0 },
            }
        }
        0x88 if header[1] & 0x43 == 2 => {
            // Only the 26-byte QoS header needs alignment. Never search
            // a payload for Identify or infer padding from the length.
            let request = match (data_pad, body) {
                (false, [_, _, 4, 0x20, request, 0]) => *request,
                (true, [super::COMMAND_TID, 0, _, _, 4, 0x20, request, 0])
                    if header[1] & 0x84 == 0 && sequence & 15 == 0 =>
                {
                    *request
                }
                _ => return None,
            };
            Reply::Metadata { sequence, request }
        }
        _ => return None,
    };
    Some((peer, reply))
}

// Call only after radiotap() has validated the presence words.
pub(super) fn accepts_tx_layout(rt: &[u8], layout: MonitorLayout) -> bool {
    layout == MonitorLayout::Extended || (rt[4] & !4 == 0 && rt[5] == 0x80 && rt[7] & 0x80 == 0)
}

// For uplink QoS data the receiver/BSSID is address 1. The One S and
// Elite 2 captures also use the receiver's universally administered
// address as the destination (address 3) for queued GIP commands.
// Keep the original header intact for CCMP authentication.
pub(super) fn xbox_destination(header: &[u8; 24], mac: Mac) -> bool {
    header[16..22] == mac
        || (header[0] == 0x88
            && header[1] & 3 == 1
            && header[4..10] == mac
            && header[16] == mac[0] & !2
            && header[17..22] == mac[1..])
}

pub(super) fn parse(
    data: &mut [u8],
    mac: Mac,
    layout: MonitorLayout,
) -> Result<Incoming<'_>, Rejection> {
    let &[0, _, lo, hi] = data.first_chunk().ok_or(Rejection::Radiotap)? else {
        return Err(Rejection::Radiotap);
    };
    let (rt, mpdu) = data
        .split_at_mut_checked(usize::from(u16::from_le_bytes([lo, hi])))
        .ok_or(Rejection::Radiotap)?;
    let Radiotap {
        flags,
        signal,
        mhz,
        rate,
        tx,
        ..
    } = radiotap(rt)?;
    let mpdu = if flags & 0x10 != 0 {
        mpdu.split_last_chunk_mut::<4>()
            .ok_or(Rejection::ShortFrame)?
            .0
    } else {
        mpdu
    };
    // Never dispatch a monitor status copy as controller input. Keep the
    // measured MT7922 and receiver status layouts (optional RATE only).
    if let Some((acked, retries)) = tx {
        if !accepts_tx_layout(rt, layout) {
            return Err(Rejection::TxCopy);
        }
        let (peer, mut stage) = match tx_reply(mpdu, mac, flags & 0x20 != 0) {
            Some(reply) => reply,
            // mt76 USB can leave four zero bytes on a monitor copy.
            // Only an explicit failure can spend the existing retry.
            // Padded positives remain diagnostic observations.
            None if layout == MonitorLayout::SlimReceiver && !acked => {
                let frame = mpdu.strip_suffix(&[0; 4]).ok_or(Rejection::TxCopy)?;
                let Some((peer, Reply::Encryption)) = tx_reply(frame, mac, false) else {
                    return Err(Rejection::TxCopy);
                };
                (peer, Reply::PaddedEncryptionFailure)
            }
            None => return Err(Rejection::TxCopy),
        };
        if let Reply::Pairing(tx) = &mut stage {
            tx.rate_500kbps = rate.filter(|&r| r != 0);
            tx.retries = retries;
        }
        return Ok(Incoming {
            peer,
            kind: Kind::Sent(stage, acked),
            signal: None,
            mhz: None,
        });
    }
    let header = mpdu.first_chunk::<24>().ok_or(Rejection::ShortFrame)?;
    let peer: Mac = header[10..16].try_into().unwrap();
    if header[4..10] != mac
        || !xbox_destination(header, mac)
        || peer == mac
        || peer[0] & 1 != 0
        || peer == [0; 6]
    {
        return Err(Rejection::Address);
    }
    if header[22] & 15 != 0 || header[1] & 0x84 != 0 {
        return Err(Rejection::FrameControl);
    }
    let kind = match (header[0], header[1] & 0x43) {
        (0x70, 0) if mpdu[24..].starts_with(&[0x70, 1]) => Kind::Pair {
            sequence: u16::from_le_bytes([header[22], header[23]]) >> 4,
            retry: header[1] & 8 != 0,
        },
        (0x70, 0) if mpdu[24..] == crate::wire::ENCRYPT_CONFIRM => Kind::Confirm,
        (0, 0) if mpdu.len() >= 28 => Kind::Associate {
            // Observed Xbox power-on capability, listen interval and
            // padding. Only this exact form is an early transmit hint.
            power_on: mpdu[24..] == [0x10, 0x0f, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        },
        (0x20, 0) if mpdu.len() >= 34 => Kind::Reassociate,
        (0xa0, 0) => Kind::Disconnect,
        (0x40, 0) => Kind::Probe,
        // A driver can include alignment padding after the QoS header,
        // even for an empty poll. Never consume an unflagged trailer.
        (0xc8, 1) if mpdu.len() == 26 || (flags & 0x20 != 0 && mpdu.len() == 28) => Kind::Poll {
            tid: mpdu[24] & 15,
            seq: u16::from_le_bytes([header[22], header[23]]) >> 4,
            retry: header[1] & 8 != 0,
            more_data: header[1] & 0x20 != 0,
        },
        (0xc8, 1) => return Err(Rejection::PollLength),
        (0x88, 1 | 0x41) => {
            let (header, body) = mpdu
                .split_first_chunk_mut::<26>()
                .ok_or(Rejection::ShortFrame)?;
            if header[24] & 0x80 != 0 {
                return Err(Rejection::Aggregated);
            } // reject aggregated payloads
            let body = if flags & 0x20 != 0 {
                body.get_mut(2..).ok_or(Rejection::Padding)?
            } else {
                body
            };
            Kind::Data(header, body)
        }
        _ => return Err(Rejection::Unsupported),
    };
    Ok(Incoming {
        peer,
        signal,
        mhz,
        kind,
    })
}
