//! Accept only Xbox traffic addressed to the temporary local BSSID.
//! Linux supplies a variable-length radiotap header, sometimes with FCS and
//! alignment padding. No radio-specific receive descriptor reaches Session.
use crate::wire::Mac;

pub(super) struct Incoming<'a> {
    pub peer: Mac,
    pub signal: Option<i8>,
    pub kind: Kind<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reply {
    Pairing,
    Association,
    Reassociation,
    Encryption,
    Metadata { sequence: u16, request: u8 },
}

pub(super) enum Kind<'a> {
    Sent(Reply, bool),
    Pair { retry: bool },
    Associate,
    Reassociate,
    Probe,
    Disconnect,
    Confirm,
    Poll { tid: u8, seq: u16, retry: bool },
    Data(&'a [u8; 26], &'a mut [u8]),
}

pub(super) fn radiotap(rt: &[u8]) -> Option<(u8, Option<i8>)> {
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
    if bits & 8 != 0 {
        end = end.next_multiple_of(2) + 4;
    } // channel
    if bits & 16 != 0 {
        end = end.next_multiple_of(2) + 2;
    } // FHSS
    let signal = if bits & 32 != 0 {
        Some(*rt.get(end)? as i8).filter(|s| (-127..=-2).contains(s))
    } else {
        None
    };
    (end <= rt.len() && flags & 0x40 == 0).then_some((flags, signal))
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
        let acked = rt.get(offset..offset + 2)?[0] & 1 == 0;
        let (header, body) = mpdu.split_first_chunk::<24>()?;
        if header[10..16] != mac || header[16..22] != mac {
            return None;
        }
        let stage = match header[0] {
            0x70 if body == crate::wire::PAIR_RESPONSE => Reply::Pairing,
            0x70 if body == crate::wire::ENCRYPT_CONFIRM => Reply::Encryption,
            0x10 if body == crate::wire::ASSOC_RESPONSE => Reply::Association,
            0x30 if body == crate::wire::ASSOC_RESPONSE => Reply::Reassociation,
            0x88 if header[1] & 0x43 == 2 && matches!(body, [_, _, 4, 0x20, _, 0]) => {
                Reply::Metadata {
                    sequence: u16::from_le_bytes([header[22], header[23]]),
                    request: body[4],
                }
            }
            _ => return None,
        };
        return Some(Incoming {
            peer: header[4..10].try_into().ok()?,
            kind: Kind::Sent(stage, acked),
            signal: None,
        });
    }
    let (flags, signal) = radiotap(rt)?;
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
            retry: header[1] & 8 != 0,
        },
        (0x70, 0) if mpdu[24..] == crate::wire::ENCRYPT_CONFIRM => Kind::Confirm,
        (0, 0) if mpdu.len() >= 28 => Kind::Associate,
        (0x20, 0) if mpdu.len() >= 34 => Kind::Reassociate,
        (0xa0, 0) => Kind::Disconnect,
        (0x40, 0) => Kind::Probe,
        (0xc8, 1) if mpdu.len() == 26 => Kind::Poll {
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
    Some(Incoming { peer, signal, kind })
}
