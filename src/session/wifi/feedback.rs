// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Optional nl80211 delivery reports for AP management frames. The request
//! socket stays synchronous and owns the AP. Losing this listener is harmless.
use super::{
    Mac, Reply,
    frames::tx_reply,
    interface::{FRAME_DATA, IFINDEX, WIPHY},
    netlink::{COOKIE, Nl80211, fields},
    socket::attach_filter,
};
use nix::{
    errno::Errno,
    libc,
    sys::socket::{self, AddressFamily, NetlinkAddr, SockFlag, SockProtocol, SockType},
};
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
};

const FRAME_TX_STATUS: u8 = 60;
const ACK: u16 = 92;
const NETLINK_ADD_MEMBERSHIP: i32 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Report {
    pub peer: Mac,
    pub cookie: u64,
    pub reply: Reply,
    pub acked: bool,
}

pub(super) struct Listener {
    pub fd: OwnedFd,
    family: u16,
    phy: u32,
    ap: u32,
    mac: Mac,
}

impl Listener {
    pub fn open(nl: &Nl80211, phy: u32, ap: u32, mac: Mac) -> io::Result<Self> {
        let group = nl.mlme.ok_or(io::ErrorKind::Unsupported)?;
        let fd = socket::socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            SockProtocol::NetlinkGeneric,
        )?;
        socket::bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0))?;
        // Do not queue any of the other MLME notifications. BPF reads
        // halfwords in network order, netlink writes in host order.
        use libc::{BPF_ABS, BPF_B, BPF_H, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET};
        let op = |code: u32, k, jf| libc::sock_filter {
            code: code as u16,
            jt: 0,
            jf,
            k,
        };
        attach_filter(
            &fd,
            &mut [
                op(BPF_LD | BPF_H | BPF_ABS, 4, 0),
                op(BPF_JMP | BPF_JEQ | BPF_K, nl.family.to_be().into(), 3),
                op(BPF_LD | BPF_B | BPF_ABS, 16, 0),
                op(BPF_JMP | BPF_JEQ | BPF_K, FRAME_TX_STATUS.into(), 1),
                op(BPF_RET | BPF_K, u32::MAX, 0),
                op(BPF_RET | BPF_K, 0, 0),
            ],
        )?;
        // SAFETY: setsockopt copies this group ID during the call.
        Errno::result(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_NETLINK,
                NETLINK_ADD_MEMBERSHIP,
                std::ptr::from_ref(&group).cast(),
                size_of_val(&group) as _,
            )
        })?;
        Ok(Self {
            fd,
            family: nl.family,
            phy,
            ap,
            mac,
        })
    }

    pub fn receive(&self, buf: &mut [u8]) -> io::Result<Option<Report>> {
        let (n, origin) = match socket::recvfrom::<NetlinkAddr>(self.fd.as_raw_fd(), buf) {
            Ok(packet) => packet,
            Err(Errno::EAGAIN | Errno::EINTR) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if !origin.is_some_and(|source| source.pid() == 0) {
            return Ok(None);
        }
        parse(&buf[..n], self.family, self.phy, self.ap, self.mac)
    }
}

// Malformed status, unrelated traffic and a negative acknowledgment are
// different observations. Only the last can ever influence a retry.
fn parse(data: &[u8], family: u16, phy: u32, ap: u32, mac: Mac) -> io::Result<Option<Report>> {
    let invalid = io::ErrorKind::InvalidData;
    let (header, attrs) = data.split_first_chunk::<20>().ok_or(invalid)?;
    if u32::from_ne_bytes(header[..4].try_into().unwrap()) as usize != data.len() {
        return Err(invalid.into());
    }
    if header[4..6] != family.to_ne_bytes()
        || header[6..16] != [0; 10]
        || header[16] != FRAME_TX_STATUS
    {
        return Ok(None);
    }
    let [Some(radio), Some(index), Some(frame), Some(cookie), ack] =
        fields(attrs, [WIPHY, IFINDEX, FRAME_DATA, COOKIE, ACK]).ok_or(invalid)?
    else {
        return Err(invalid.into());
    };
    if radio.len() != 4
        || index.len() != 4
        || frame.len() < 24
        || ack.is_some_and(|v| !v.is_empty())
    {
        return Err(invalid.into());
    }
    let cookie = u64::from_ne_bytes(cookie.try_into().map_err(|_| invalid)?);
    if radio != phy.to_ne_bytes() || index != ap.to_ne_bytes() {
        return Ok(None);
    }
    let Some((peer, reply @ (Reply::Pairing(_) | Reply::Encryption))) = tx_reply(frame, mac, false)
    else {
        return Ok(None);
    };
    Ok(Some(Report {
        peer,
        cookie,
        reply,
        acked: ack.is_some(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        session::wifi::{frames::PairingTx, netlink::Attributes},
        wire::{self, tests::AP},
    };

    const PEER: Mac = [2; 6];
    const ID: u64 = 0x0123_4567_89ab_cdef;

    fn message(frame: &[u8], extra: impl FnOnce(&mut Attributes)) -> Vec<u8> {
        let mut attrs = Attributes::default();
        attrs.number(WIPHY, 5);
        attrs.number(IFINDEX, 19);
        attrs.put(FRAME_DATA, frame);
        attrs.put(COOKIE, &ID.to_ne_bytes());
        extra(&mut attrs);
        let mut data = vec![0; 20];
        data[..4].copy_from_slice(&(20 + attrs.bytes().len() as u32).to_ne_bytes());
        data[4..6].copy_from_slice(&41u16.to_ne_bytes());
        data[16] = FRAME_TX_STATUS;
        data[17] = 1;
        data.extend(attrs.bytes());
        data
    }

    #[test]
    fn only_complete_status_for_our_ap_and_reply_is_actionable() {
        let mut frame = wire::frame(0x70, AP, PEER, &wire::PAIR_RESPONSE);
        frame[22..24].copy_from_slice(&0xbcd0u16.to_le_bytes());
        let read = |data: &[u8]| parse(data, 41, 5, 19, AP);
        let ack = message(&frame, |attrs| attrs.put(ACK, &[]));
        let report = read(&ack).unwrap().unwrap();
        assert_eq!(report.peer, PEER);
        assert_eq!(report.cookie, ID);
        assert!(report.acked);
        assert_eq!(
            report.reply,
            Reply::Pairing(PairingTx {
                sequence: 0xbcd,
                rate_500kbps: None,
                retries: None,
            })
        );
        for n in 0..ack.len() {
            assert_eq!(
                read(&ack[..n]).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert!(parse(&ack, 42, 5, 19, AP).unwrap().is_none());
        assert!(parse(&ack, 41, 6, 19, AP).unwrap().is_none());
        assert!(parse(&ack, 41, 5, 20, AP).unwrap().is_none());
        for i in [6, 8, 12, 16] {
            let mut other = ack.clone();
            other[i] ^= 1;
            assert!(read(&other).unwrap().is_none());
        }
        for i in [0, 1, 4, 10, 16, 22, 24] {
            let mut other = frame.clone();
            other[i] ^= 1;
            assert!(read(&message(&other, |_| {})).unwrap().is_none());
        }
        for field in [COOKIE, FRAME_DATA, IFINDEX, WIPHY] {
            assert!(read(&message(&frame, |attrs| attrs.put(field, &[]))).is_err());
        }
        assert!(read(&message(&frame, |attrs| attrs.put(ACK, &[1]))).is_err());
        let mut malformed = ack;
        let end = malformed.len() - 4;
        malformed[end..end + 2].copy_from_slice(&5u16.to_ne_bytes());
        assert!(read(&malformed).is_err());
        let confirm = wire::frame(0x70, AP, PEER, &wire::ENCRYPT_CONFIRM);
        let miss = read(&message(&confirm, |_| {})).unwrap().unwrap();
        assert_eq!(miss.reply, Reply::Encryption);
        assert!(!miss.acked);
    }
}
