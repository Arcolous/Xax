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

pub(super) struct Radiotap {
    pub flags: u8,
    pub signal: Option<i8>,
    pub mhz: Option<u16>,
    #[cfg(test)]
    pub tsft: Option<u64>,
    pub rate: Option<u8>,
    pub tx: Option<(bool, Option<u8>)>,
}

pub(super) fn radiotap(rt: &[u8]) -> Option<Radiotap> {
    let bits = u32::from_le_bytes(rt.get(4..8)?.try_into().ok()?);
    let mut end = 8usize;
    let mut extended_fields = false;
    while rt[end - 1] & 128 != 0 {
        let word = u32::from_le_bytes(rt.get(end..end + 4)?.try_into().ok()?);
        extended_fields |= word & 0x7fff_ffff != 0;
        end += 4;
    }
    // Offsets are aligned relative to the beginning of radiotap, including
    // every presence word. Never read past it into the 802.11 header.
    let mut take = |alignment, size| {
        let start = end.next_multiple_of(alignment);
        end = start + size;
        rt.get(start..end)
    };
    #[cfg(test)]
    let mut tsft = None;
    if bits & 1 != 0 {
        let _timestamp = take(8, 8)?;
        #[cfg(test)]
        {
            tsft = Some(u64::from_le_bytes(_timestamp.try_into().ok()?));
        }
    }
    let flags = if bits & 2 != 0 { take(1, 1)?[0] } else { 0 };
    if flags & 0x40 != 0 {
        return None; // BADFCS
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
            return None;
        }
        // Noise, lock quality, attenuation, power, antenna and dB signal/noise.
        for bit in 6..=13 {
            if bits & (1 << bit) != 0 {
                let size = if (7..=9).contains(&bit) { 2 } else { 1 };
                take(size, size)?;
            }
        }
        let tx_flags = u16::from_le_bytes(take(2, 2)?.try_into().ok()?);
        // Only FAIL, CTS and RTS describe an ACK-capable status. NOACK,
        // NOSEQ and ORDER include our own outgoing injection requests.
        if tx_flags & !7 != 0 {
            return None;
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
    Some(Radiotap {
        flags,
        signal,
        mhz,
        #[cfg(test)]
        tsft,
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

pub(super) fn parse(data: &mut [u8], mac: Mac, generic_card: bool) -> Option<Incoming<'_>> {
    let &[0, _, lo, hi] = data.first_chunk()? else {
        return None;
    };
    let (rt, mpdu) = data.split_at_mut_checked(usize::from(u16::from_le_bytes([lo, hi])))?;
    let Radiotap {
        flags,
        signal,
        mhz,
        rate,
        tx,
        ..
    } = radiotap(rt)?;
    let mpdu = if flags & 0x10 != 0 {
        mpdu.split_last_chunk_mut::<4>()?.0
    } else {
        mpdu
    };
    // Never dispatch a monitor status copy as controller input. Keep the
    // measured MT7922 and receiver status layouts (optional RATE only).
    if let Some((acked, retries)) = tx {
        if !generic_card && (rt[4] & !4 != 0 || rt[5] != 0x80 || rt[7] & 0x80 != 0) {
            return None;
        }
        let (peer, mut stage) = tx_reply(mpdu, mac, flags & 0x20 != 0)?;
        if let Reply::Pairing(tx) = &mut stage {
            tx.rate_500kbps = rate.filter(|&r| r != 0);
            tx.retries = retries;
        }
        return Some(Incoming {
            peer,
            kind: Kind::Sent(stage, acked),
            signal: None,
            mhz: None,
        });
    }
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
