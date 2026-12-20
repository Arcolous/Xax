//! Accept only Xbox traffic addressed to the temporary local BSSID.
//! Linux supplies a variable-length radiotap header, sometimes with FCS and
//! alignment padding. No radio-specific receive descriptor reaches Session.
use crate::wire::Mac;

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
    Metadata { sequence: u16, request: u8 },
}

pub(super) enum Kind<'a> {
    Sent(Reply, bool),
    Pair { sequence: u16, retry: bool },
    Associate { power_on: bool },
    Reassociate,
    Probe,
    Disconnect,
    Confirm,
    Poll { tid: u8, seq: u16, retry: bool },
    Data(&'a [u8; 26], &'a mut [u8]),
}

pub(super) fn radiotap(rt: &[u8]) -> Option<(u8, Option<i8>, Option<u16>)> {
    let bits = u32::from_le_bytes(rt.get(4..8)?.try_into().ok()?);
    let mut end = 8;
    while rt[end - 1] & 128 != 0 {
        end += 4;
        rt.get(..end)?;
    }
    if bits & 1 != 0 {
        end = end.next_multiple_of(8) + 8;
    } // TSFT
    let mut flags = 0;
    if bits & 2 != 0 {
        flags = *rt.get(end)?;
        end += 1;
    }
    if bits & 4 != 0 {
        end += 1;
    } // rate
    let mhz = if bits & 8 != 0 {
        let start = end.next_multiple_of(2);
        end = start + 4; // channel frequency and flags
        Some(u16::from_le_bytes(
            rt.get(start..start + 2)?.try_into().ok()?,
        ))
        .filter(|&f| f != 0)
    } else {
        None
    };
    if bits & 16 != 0 {
        end = end.next_multiple_of(2) + 2;
    } // FHSS
    let signal = if bits & 32 != 0 {
        Some(*rt.get(end)? as i8).filter(|s| (-127..=-2).contains(s))
    } else {
        None
    };
    (end <= rt.len() && flags & 0x40 == 0).then_some((flags, signal, mhz))
}

// Both monitor copies and nl80211 reports contain the transmitted MPDU.
// They supply different metadata, but must identify the same reply.
pub(super) fn tx_reply(mpdu: &[u8], mac: Mac) -> Option<(Mac, Reply)> {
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
        0x88 if header[1] & 0x43 == 2 && matches!(body, [_, _, 4, 0x20, _, 0]) => Reply::Metadata {
            sequence,
            request: body[4],
        },
        _ => return None,
    };
    Some((peer, reply))
}

pub(super) fn parse(data: &mut [u8], mac: Mac) -> Option<Incoming<'_>> {
    let &[0, _, lo, hi] = data.first_chunk()? else {
        return None;
    };
    let (rt, mpdu) = data.split_at_mut_checked(usize::from(u16::from_le_bytes([lo, hi])))?;
    // Linux TX status has only an optional legacy rate before TX_FLAGS.
    // Never dispatch a status copy as incoming controller input.
    if rt.get(5)? & 0x80 != 0 {
        let offset = match u16::from_le_bytes([rt[4], rt[5]]) {
            0x8000 => 8,
            0x8004 => 10,
            _ => return None,
        };
        if rt.get(7)? & 0x80 != 0 {
            return None; // extended presence words would shift the TX fields
        }
        let flags = rt.get(offset..offset + 2)?[0];
        // NOACK cannot prove delivery. NOSEQ and ORDER are requests in
        // outgoing radiotap headers, never mac80211 delivery feedback.
        if flags & 0x38 != 0 {
            return None;
        }
        let acked = flags & 1 == 0;
        let (peer, mut stage) = tx_reply(mpdu, mac)?;
        if let Reply::Pairing(tx) = &mut stage {
            // RATE is optional. DATA_RETRIES follows TX_FLAGS and
            // the optional one-byte RTS_RETRIES field.
            tx.rate_500kbps = (offset == 10 && rt[8] != 0).then_some(rt[8]);
            if rt[6] & 2 != 0 {
                tx.retries = Some(*rt.get(offset + 2 + usize::from(rt[6] & 1))?);
            }
        }
        return Some(Incoming {
            peer,
            kind: Kind::Sent(stage, acked),
            signal: None,
            mhz: None,
        });
    }
    let (flags, signal, mhz) = radiotap(rt)?;
    let mpdu = if flags & 0x10 != 0 {
        mpdu.split_last_chunk_mut::<4>()?.0
    } else {
        mpdu
    };
    let header = mpdu.first_chunk::<24>()?;
    let peer: Mac = header[10..16].try_into().ok()?;
    if header[4..10] != mac
        || header[16..22] != mac
        || peer == mac
        || peer[0] & 1 != 0
        || peer == [0; 6]
        || header[22] & 15 != 0
        || header[1] & 0x84 != 0
    {
        return None; // no fragments, four-address frames or HT control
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
        },
        (0x88, 1 | 0x41) => {
            let (header, body) = mpdu.split_first_chunk_mut::<26>()?;
            if header[24] & 0x80 != 0 {
                return None;
            } // reject aggregated payloads
            let body = if flags & 0x20 != 0 {
                body.get_mut(2..)?
            } else {
                body
            };
            Kind::Data(header, body)
        }
        _ => return None,
    };
    Some(Incoming {
        peer,
        signal,
        mhz,
        kind,
    })
}
