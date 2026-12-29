// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Linux extended errors from the generic card's startup socket only.
//! Do not print the echoed request, a cookie, or raw attribute values.
use super::{attributes, fields, libc};

const MSG: u16 = 1;
const OFFS: u16 = 2;
const MISS_TYPE: u16 = 5;

// NLMSGERR_ATTR_OFFS is relative to the original netlink header. Only
// report an attribute ID if the offset lands on its actual boundary.
fn attribute_at(request: &[u8], offset: u32) -> Option<u16> {
    let mut pos = 20;
    for (kind, value) in attributes(request.get(pos..)?) {
        if pos == offset as usize {
            return Some(kind);
        }
        pos += 4 + value.len().next_multiple_of(4);
    }
    None
}

pub(super) fn detail(packet: &[u8], request: &[u8], errno: i32) -> Option<String> {
    let header = packet.first_chunk::<36>()?;
    let size = u32::from_ne_bytes(header[..4].try_into().ok()?) as usize;
    let flags = u16::from_ne_bytes([header[6], header[7]]);
    if header[4..6] != (libc::NLMSG_ERROR as u16).to_ne_bytes()
        || flags & libc::NLM_F_ACK_TLVS as u16 == 0
        || header[8..12] != *request.get(8..12)?
        || errno <= 0
        || header[16..20] != (-errno).to_ne_bytes()
        || header[20..32] != request[..12]
    {
        return None;
    }
    // struct nlmsgerr always includes the request header. Unless capped,
    // the aligned original payload precedes the extended attributes too.
    let echo = if flags & libc::NLM_F_CAPPED as u16 != 0 {
        16
    } else {
        request.len().next_multiple_of(4)
    };
    let [message, offset, missing] = fields(packet.get(20 + echo..size)?, [MSG, OFFS, MISS_TYPE])?;
    let (mut position, mut attribute, mut missing_id) = (None, None, None);
    let mut parts = Vec::new();
    if let Some(bytes) = message {
        let body = bytes.strip_suffix(&[0])?;
        if body.len() > 256 || !body.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
            return None;
        }
        let text = std::str::from_utf8(body).ok()?.trim();
        if !text.is_empty() {
            parts.push(text.to_owned());
        }
    }
    if let Some(bytes) = offset {
        let pos = u32::from_ne_bytes(bytes.try_into().ok()?);
        position = Some(pos);
        attribute = attribute_at(request, pos);
        if let Some(id) = attribute {
            parts.push(format!("attribute {id} at byte {pos}"));
        } else if (pos as usize) < request.len() {
            parts.push(format!("byte {pos}"));
        }
    }
    if let Some(bytes) = missing {
        let id = u32::from_ne_bytes(bytes.try_into().ok()?);
        missing_id = Some(id);
        parts.push(format!("missing attribute {id}"));
    }
    if parts.is_empty() {
        return None;
    }
    crate::session::wifi::diagnose::kernel(
        *request.get(16)?,
        errno,
        attribute,
        position,
        missing_id,
    );
    Some(parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::super::{Attributes, Reply, parse};
    use super::*;

    fn error(capped: bool, attrs: &Attributes) -> (Vec<u8>, Vec<u8>) {
        let mut request = vec![0; 20];
        let mut fields = Attributes::default();
        fields.put(6, &[1; 6]);
        fields.put(52, b"private-network");
        request.extend(fields.bytes());
        let size = request.len() as u32;
        request[..4].copy_from_slice(&size.to_ne_bytes());
        request[4..6].copy_from_slice(&42u16.to_ne_bytes());
        request[8..12].copy_from_slice(&11u32.to_ne_bytes());
        request[16] = 15;
        let mut packet = vec![0; 16];
        packet[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        let flags = libc::NLM_F_ACK_TLVS | if capped { libc::NLM_F_CAPPED } else { 0 };
        packet[6..8].copy_from_slice(&(flags as u16).to_ne_bytes());
        packet[8..12].copy_from_slice(&11u32.to_ne_bytes());
        packet.extend((-libc::EINVAL).to_ne_bytes());
        packet.extend(if capped { &request[..16] } else { &request });
        packet.extend(attrs.bytes());
        let size = packet.len() as u32;
        packet[..4].copy_from_slice(&size.to_ne_bytes());
        (packet, request)
    }

    #[test]
    fn setup_errors_skip_the_request_and_preserve_errno() {
        let mut attrs = Attributes::default();
        attrs.put(MSG, b"invalid beacon\0");
        attrs.number(OFFS, 32);
        attrs.number(MISS_TYPE, 14);
        attrs.put(3, b"private-cookie");
        for capped in [true, false] {
            let (packet, request) = error(capped, &attrs);
            assert_eq!(
                detail(&packet, &request, libc::EINVAL).as_deref(),
                Some("invalid beacon · attribute 52 at byte 32 · missing attribute 14")
            );
            assert_eq!(
                parse(&packet, 42, 11, Reply::Ack, &mut Vec::new())
                    .unwrap_err()
                    .raw_os_error(),
                Some(libc::EINVAL)
            );
            for n in 0..packet.len() {
                assert!(detail(&packet[..n], &request, libc::EINVAL).is_none());
            }
            assert!(detail(&packet, &request, libc::EBUSY).is_none());
            for pos in [4, 8, 16, 20, 24, 28] {
                let mut wrong = packet.clone();
                wrong[pos] ^= 1;
                assert!(detail(&wrong, &request, libc::EINVAL).is_none());
            }
            let mut unflagged = packet;
            unflagged[6..8].fill(0);
            assert!(detail(&unflagged, &request, libc::EINVAL).is_none());
        }
    }

    #[test]
    fn malformed_details_cannot_reach_the_log() {
        for msg in [
            &b"not terminated"[..],
            b"control\n\0",
            b"a\0b\0",
            b"\xff\0",
            "control\u{202e}\0".as_bytes(),
            &[b'x'; 270],
        ] {
            let mut attrs = Attributes::default();
            attrs.put(MSG, msg);
            let (packet, request) = error(false, &attrs);
            assert!(detail(&packet, &request, libc::EINVAL).is_none());
        }
        let mut attrs = Attributes::default();
        attrs.number(OFFS, 21);
        let (packet, request) = error(true, &attrs);
        assert_eq!(
            detail(&packet, &request, libc::EINVAL).as_deref(),
            Some("byte 21")
        );
        attrs.number(OFFS, 20);
        let (packet, request) = error(false, &attrs);
        assert!(detail(&packet, &request, libc::EINVAL).is_none());
    }
}
