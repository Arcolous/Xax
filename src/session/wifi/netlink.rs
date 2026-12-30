// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Small synchronous Linux UAPI client. Large radio capabilities span multiple messages.
//! Keep asynchronous management TX feedback off the request socket.
mod extack;
use nix::{
    libc,
    poll::{PollFd, PollFlags, poll},
    sys::socket::{self, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType},
};
use std::{
    cell::{Cell, RefCell},
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
};

#[derive(Default)]
pub(super) struct Attributes(Vec<u8>);

impl Attributes {
    pub fn put(&mut self, kind: u16, bytes: &[u8]) {
        let length = 4 + bytes.len();
        self.0.extend((length as u16).to_ne_bytes());
        self.0.extend(kind.to_ne_bytes());
        self.0.extend(bytes);
        self.0.resize(self.0.len().next_multiple_of(4), 0);
    }

    pub fn number(&mut self, kind: u16, value: u32) {
        self.put(kind, &value.to_ne_bytes());
    }

    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

pub(super) fn attributes(mut data: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let &[a, b, c, d] = data.first_chunk()?;
        let len = usize::from(u16::from_ne_bytes([a, b]));
        let value = data.get(4..len)?;
        data = data.get(len.next_multiple_of(4)..)?;
        Some((u16::from_ne_bytes([c, d]) & 0x3fff, value))
    })
}

pub(super) fn values(data: &[u8], kind: u16) -> impl Iterator<Item = &[u8]> {
    attributes(data).filter_map(move |(id, value)| (id == kind).then_some(value))
}

pub(super) fn get(data: &[u8], kind: u16) -> Option<&[u8]> {
    values(data, kind).next()
}

// For a single record (never a split dump), reject duplicate selected
// fields and truncated tails. Missing optional attributes stay distinguishable.
pub(super) fn fields<const N: usize>(data: &[u8], ids: [u16; N]) -> Option<[Option<&[u8]>; N]> {
    let mut values = [None; N];
    let mut len = 0;
    for (kind, value) in attributes(data) {
        len += 4 + value.len().next_multiple_of(4);
        if let Some(i) = ids.iter().position(|&id| id == kind)
            && values[i].replace(value).is_some()
        {
            return None;
        }
    }
    (len == data.len()).then_some(values)
}

pub(super) fn number(data: &[u8], kind: u16) -> Option<u32> {
    Some(u32::from_ne_bytes(get(data, kind)?.try_into().ok()?))
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid kernel netlink reply")
}

// NL80211_CMD_FRAME and NL80211_ATTR_COOKIE from linux/nl80211.h.
pub(super) const FRAME: u8 = 59;
pub(super) const COOKIE: u16 = 88;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Reply {
    Ack,
    ImmediateAck,
    Query,
    Frame,
    Dump,
}

struct Socket {
    fd: OwnedFd,
    seq: Cell<u32>,
    buffers: RefCell<Buffers>,
    setup_diagnostics: bool,
}

#[derive(Default)]
struct Buffers {
    request: Vec<u8>,
    receive: Vec<u8>,
}

impl Socket {
    fn new(protocol: SockProtocol) -> io::Result<Self> {
        let fd = socket::socket(
            AddressFamily::Netlink,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC,
            protocol,
        )?;
        Ok(Self {
            fd,
            seq: Cell::new(0),
            buffers: RefCell::default(),
            setup_diagnostics: false,
        })
    }

    fn request(
        &self,
        kind: u16,
        header: &[u8],
        attrs: &Attributes,
        reply: Reply,
    ) -> io::Result<Vec<u8>> {
        let seq = self.seq.get().wrapping_add(1);
        self.seq.set(seq);
        let len = 16 + header.len() + attrs.bytes().len();
        // Requests on this socket are synchronous. Retain the storage across
        // submissions, including the receive buffer for immediate TX cookies.
        let Buffers {
            request: bytes,
            receive,
        } = &mut *self.buffers.borrow_mut();
        bytes.clear();
        bytes.reserve(len);
        bytes.extend((len as u32).to_ne_bytes());
        bytes.extend(kind.to_ne_bytes());
        let flags = libc::NLM_F_REQUEST
            | match reply {
                Reply::Query | Reply::Frame => 0,
                Reply::Dump => libc::NLM_F_DUMP,
                Reply::Ack | Reply::ImmediateAck => libc::NLM_F_ACK,
            };
        bytes.extend((flags as u16).to_ne_bytes());
        bytes.extend(seq.to_ne_bytes());
        bytes.extend([0; 4]);
        bytes.extend(header);
        bytes.extend(attrs.bytes());
        let fd = self.fd.as_raw_fd();
        // The FRAME cookie and immediate ACKs are produced in the request
        // handler. Never wait for a lost reply on the controller input loop.
        let (flags, timeout) = if matches!(reply, Reply::Frame | Reply::ImmediateAck) {
            (MsgFlags::MSG_DONTWAIT, 0u16)
        } else {
            (MsgFlags::empty(), 1000u16)
        };
        socket::sendto(fd, bytes, &NetlinkAddr::new(0, 0), flags)?;
        let reply = if reply == Reply::ImmediateAck {
            Reply::Ack
        } else {
            reply
        };
        let limit = if reply == Reply::Dump { 65536 } else { 8192 };
        if receive.len() < limit {
            receive.resize(limit, 0);
        }
        let mut result = Vec::new();
        loop {
            if poll(
                &mut [PollFd::new(self.fd.as_fd(), PollFlags::POLLIN)],
                timeout,
            )? == 0
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let (n, origin) = socket::recvfrom::<NetlinkAddr>(fd, &mut receive[..limit])?;
            if !origin.is_some_and(|a| a.pid() == 0) || n == 0 {
                return Err(invalid());
            }
            let packet = &receive[..n];
            let parsed = parse(packet, kind, seq, reply, &mut result);
            // Preserve the original errno. A diagnostic cannot affect the
            // caller's response to a failed submission or a busy device.
            if let Err(e) = &parsed
                && self.setup_diagnostics
                && reply != Reply::Frame
                && let Some(errno) = e.raw_os_error()
            {
                if let Some(detail) = extack::detail(packet, bytes, errno) {
                    eprintln!("Wi-Fi setup · nl80211 command {} · {detail}", header[0]);
                } else {
                    super::diagnose::kernel(header[0], errno, None, None, None);
                }
            }
            if parsed? {
                return Ok(result);
            }
        }
    }
}

// Append generic netlink attributes only. For a split dump, wait for DONE
// and discard the whole snapshot if the kernel flags a concurrent change.
fn parse(
    mut bytes: &[u8],
    kind: u16,
    seq: u32,
    reply: Reply,
    result: &mut Vec<u8>,
) -> io::Result<bool> {
    while !bytes.is_empty() {
        let h = bytes.first_chunk::<20>().ok_or_else(invalid)?;
        let size = u32::from_ne_bytes(h[..4].try_into().unwrap()) as usize;
        let flags = u16::from_ne_bytes([h[6], h[7]]);
        if !(20..=bytes.len()).contains(&size) {
            return Err(invalid());
        }
        // An interrupted request can leave a reply queued on this socket.
        // Discard older replies (including errors) before interpreting them.
        let received = u32::from_ne_bytes(h[8..12].try_into().unwrap());
        if seq.wrapping_sub(received) as i32 > 0 {
            bytes = bytes.get(size.next_multiple_of(4)..).ok_or_else(invalid)?;
            continue;
        }
        if received != seq || flags & libc::NLM_F_DUMP_INTR as u16 != 0 {
            return Err(invalid());
        }
        let msg = u16::from_ne_bytes([h[4], h[5]]);
        if msg == libc::NLMSG_ERROR as u16 || msg == libc::NLMSG_DONE as u16 {
            let code = i32::from_ne_bytes(h[16..20].try_into().unwrap());
            if code < 0 {
                return Err(io::Error::from_raw_os_error(
                    code.checked_neg().ok_or_else(invalid)?,
                ));
            }
            let expected = if msg == libc::NLMSG_DONE as u16 {
                Reply::Dump
            } else {
                Reply::Ack
            };
            if code != 0 || reply != expected {
                return Err(invalid());
            }
            return Ok(true);
        }
        if msg != kind || reply == Reply::Ack {
            return Err(invalid());
        }
        if reply == Reply::Frame {
            let [Some(cookie)] = fields(&bytes[20..size], [COOKIE]).ok_or_else(invalid)? else {
                return Err(invalid());
            };
            if h[16] != FRAME || cookie.len() != 8 {
                return Err(invalid());
            }
            result.extend_from_slice(cookie);
            return Ok(true);
        }
        result.extend_from_slice(&bytes[20..size]);
        if reply == Reply::Query {
            return Ok(true);
        }
        bytes = bytes.get(size.next_multiple_of(4)..).ok_or_else(invalid)?;
    }
    Ok(false)
}

pub(super) struct Nl80211 {
    socket: Socket,
    pub family: u16,
    pub mlme: Option<u32>,
    pub scan: Option<u32>,
}

// CTRL_ATTR_MCAST_GROUPS contains nested NAME/ID pairs. The group ID
// is dynamically assigned, independent of the nl80211 family ID.
fn group_id(data: &[u8], name: &[u8]) -> Option<u32> {
    attributes(get(data, libc::CTRL_ATTR_MCAST_GROUPS as u16)?)
        .find(|(_, group)| get(group, 1) == Some(name))
        .and_then(|(_, group)| number(group, 2))
        .filter(|&id| id != 0)
}

pub(super) fn listener() -> io::Result<OwnedFd> {
    let fd = socket::socket(
        AddressFamily::Netlink,
        SockType::Raw,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        SockProtocol::NetlinkGeneric,
    )?;
    socket::bind(fd.as_raw_fd(), &NetlinkAddr::new(0, 0))?;
    Ok(fd)
}

pub(super) fn subscribe(fd: &OwnedFd, group: u32) -> io::Result<()> {
    const NETLINK_ADD_MEMBERSHIP: i32 = 1;
    // SAFETY: setsockopt copies this group ID during the call.
    nix::errno::Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_NETLINK,
            NETLINK_ADD_MEMBERSHIP,
            std::ptr::from_ref(&group).cast(),
            size_of_val(&group) as _,
        )
    })?;
    Ok(())
}

impl Nl80211 {
    pub fn setup_diagnostics(&mut self, enable: bool) {
        if enable == self.socket.setup_diagnostics {
            return;
        }
        let value = i32::from(enable);
        // SAFETY: the kernel copies this socket-local integer during the call.
        let result = unsafe {
            libc::setsockopt(
                self.socket.fd.as_raw_fd(),
                libc::SOL_NETLINK,
                libc::NETLINK_EXT_ACK,
                std::ptr::from_ref(&value).cast(),
                size_of_val(&value) as _,
            )
        };
        self.socket.setup_diagnostics = enable && result == 0;
        if result != 0 {
            eprintln!(
                "Could not update Wi-Fi setup diagnostics ({})",
                io::Error::last_os_error()
            );
        }
    }

    pub fn open() -> io::Result<Self> {
        let socket = Socket::new(SockProtocol::NetlinkGeneric)?;
        let mut attrs = Attributes::default();
        attrs.put(libc::CTRL_ATTR_FAMILY_NAME as u16, b"nl80211\0");
        let data = socket.request(
            libc::GENL_ID_CTRL as u16,
            &[libc::CTRL_CMD_GETFAMILY as u8, 1, 0, 0],
            &attrs,
            Reply::Query,
        )?;
        let family = get(&data, libc::CTRL_ATTR_FAMILY_ID as u16)
            .and_then(|b| b.try_into().ok())
            .map(u16::from_ne_bytes)
            .ok_or_else(invalid)?;
        Ok(Self {
            socket,
            family,
            mlme: group_id(&data, b"mlme\0"),
            scan: group_id(&data, b"scan\0"),
        })
    }

    pub fn independent(&self) -> io::Result<Self> {
        Ok(Self {
            socket: Socket::new(SockProtocol::NetlinkGeneric)?,
            family: self.family,
            mlme: self.mlme,
            scan: self.scan,
        })
    }

    pub fn query(&self, cmd: u8, attrs: &Attributes) -> io::Result<Vec<u8>> {
        self.socket
            .request(self.family, &[cmd, 1, 0, 0], attrs, Reply::Query)
    }

    pub fn submit_frame(&self, attrs: &Attributes) -> io::Result<u64> {
        let cookie = self
            .socket
            .request(self.family, &[FRAME, 1, 0, 0], attrs, Reply::Frame)?;
        Ok(u64::from_ne_bytes(
            cookie.try_into().map_err(|_| invalid())?,
        ))
    }

    pub fn dump(&self, cmd: u8, attrs: &Attributes) -> io::Result<Vec<u8>> {
        self.socket
            .request(self.family, &[cmd, 1, 0, 0], attrs, Reply::Dump)
    }

    pub fn apply(&self, cmd: u8, attrs: &Attributes) -> io::Result<()> {
        self.socket
            .request(self.family, &[cmd, 1, 0, 0], attrs, Reply::Ack)
            .map(drop)
    }

    pub fn apply_immediate(&self, cmd: u8, attrs: &Attributes) -> io::Result<()> {
        self.socket
            .request(self.family, &[cmd, 1, 0, 0], attrs, Reply::ImmediateAck)
            .map(drop)
    }
}

// RTM_SETLINK addresses only a newly created device by kernel index.
fn link_info(index: u32) -> [u8; 16] {
    let mut info = [0; 16]; // struct ifinfomsg
    info[4..8].copy_from_slice(&index.to_ne_bytes());
    info
}

fn update_link(info: &[u8; 16], attrs: &Attributes) -> io::Result<()> {
    Socket::new(SockProtocol::NetlinkRoute)?
        .request(libc::RTM_SETLINK, info, attrs, Reply::Ack)
        .map(drop)
}

fn ap_address_mode() -> Attributes {
    // linux/if_link.h. Equivalent to "ip link set ... addrgenmode none".
    const IFLA_INET6_ADDR_GEN_MODE: u16 = 8;
    const IN6_ADDR_GEN_MODE_NONE: u8 = 1;
    let mut ipv6 = Attributes::default();
    ipv6.put(IFLA_INET6_ADDR_GEN_MODE, &[IN6_ADDR_GEN_MODE_NONE]);
    let mut families = Attributes::default();
    families.put(libc::AF_INET6 as u16, ipv6.bytes());
    let mut attrs = Attributes::default();
    attrs.put(libc::IFLA_AF_SPEC, families.bytes());
    attrs
}

// Xbox traffic never uses IP. Suppress link-local address generation before
// IFF_UP so desktop services do not advertise on the temporary AP.
pub(super) fn suppress_ap_addrgen(index: u32) -> io::Result<()> {
    // IPv6 or its per-link configuration may be unavailable.
    update_link(&link_info(index), &ap_address_mode()).or_else(|e| match e.raw_os_error() {
        Some(libc::EAFNOSUPPORT | libc::EOPNOTSUPP) => Ok(()),
        _ => Err(e),
    })
}

pub(super) fn set_monitor_mtu(index: u32, mtu: u32) -> io::Result<()> {
    let mut attrs = Attributes::default();
    attrs.number(libc::IFLA_MTU, mtu);
    update_link(&link_info(index), &attrs)
}

pub(super) fn set_link(index: u32, up: bool, mac: Option<&crate::wire::Mac>) -> io::Result<()> {
    let mut info = link_info(index);
    if up {
        info[8..12].copy_from_slice(&libc::IFF_UP.to_ne_bytes());
    }
    info[12..16].copy_from_slice(&libc::IFF_UP.to_ne_bytes());
    let mut attrs = Attributes::default();
    if let Some(mac) = mac {
        attrs.put(1, mac); // IFLA_ADDRESS
    }
    update_link(&info, &attrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Linux nl80211 and NETLINK_EXT_ACK"]
    fn linux_wifi_setup_diagnostics_are_socket_local() -> io::Result<()> {
        fn enabled(nl: &Nl80211) -> io::Result<bool> {
            let mut value = 0i32;
            let mut len = size_of_val(&value) as libc::socklen_t;
            // SAFETY: value and its length are writable for this call.
            let result = unsafe {
                libc::getsockopt(
                    nl.socket.fd.as_raw_fd(),
                    libc::SOL_NETLINK,
                    libc::NETLINK_EXT_ACK,
                    std::ptr::from_mut(&mut value).cast(),
                    &mut len,
                )
            };
            if result != 0 {
                return Err(io::Error::last_os_error());
            }
            assert_eq!(len as usize, size_of_val(&value));
            assert_eq!(nl.socket.setup_diagnostics, value != 0);
            Ok(value != 0)
        }
        let mut setup = Nl80211::open()?;
        let other = Nl80211::open()?;
        assert!(!enabled(&setup)?);
        setup.setup_diagnostics(true);
        assert!(enabled(&setup)?);
        assert!(!enabled(&other)?);
        setup.setup_diagnostics(false);
        assert!(!enabled(&setup)?);
        Ok(())
    }

    #[test]
    fn ap_address_mode_targets_only_ipv6_without_changing_link_flags() {
        let info = link_info(0x1234);
        assert_eq!(&info[..4], &[0; 4]);
        assert_eq!(&info[4..8], &0x1234u32.to_ne_bytes());
        assert_eq!(&info[8..], &[0; 8]);

        let attrs = ap_address_mode();
        // Native-endian attribute headers, nested AF_INET6, one padded u8.
        let mut expected = [16u16, 26, 12, 10, 5, 8]
            .into_iter()
            .flat_map(u16::to_ne_bytes)
            .collect::<Vec<_>>();
        expected.extend([1, 0, 0, 0]);
        assert_eq!(attrs.bytes(), expected);
    }

    #[test]
    fn checked_attribute_lengths_and_kernel_ack() {
        let mut a = Attributes::default();
        a.put(1, &[8, 9, 10]);
        a.number(3, 42);
        assert_eq!(get(a.bytes(), 1), Some([8, 9, 10].as_slice()));
        assert_eq!(number(a.bytes(), 3), Some(42));
        for n in 0..a.bytes().len() {
            assert_eq!(number(&a.bytes()[..n], 3), None);
        }
        for len in [0, 1, 3, 5, 255] {
            assert_eq!(attributes(&[len, 0, 1, 0]).next(), None);
        }
        let mut ack = [0; 20];
        ack[..4].copy_from_slice(&20u32.to_ne_bytes());
        ack[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        ack[8..12].copy_from_slice(&1u32.to_ne_bytes());
        assert!(parse(&ack, 32, 0, Reply::Ack, &mut Vec::new()).is_err());
        assert!(parse(&ack, 32, 1, Reply::Query, &mut Vec::new()).is_err());
        assert!(parse(&ack, 32, 1, Reply::Ack, &mut Vec::new()).unwrap());
        ack[16..20].copy_from_slice(&(-libc::EBUSY).to_ne_bytes());
        assert_eq!(
            parse(&ack, 32, 1, Reply::Ack, &mut Vec::new())
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EBUSY)
        );
    }

    #[test]
    fn stale_frame_replies_cannot_complete_or_fail_the_next_request() -> io::Result<()> {
        let mut stale = [0; 24];
        stale[..4].copy_from_slice(&24u32.to_ne_bytes());
        stale[4..6].copy_from_slice(&32u16.to_ne_bytes());
        stale[8..12].copy_from_slice(&u32::MAX.to_ne_bytes());
        stale[20..].copy_from_slice(&[4, 0, 1, 0]);
        let mut result = Vec::new();
        assert!(!parse(&stale, 32, 0, Reply::Query, &mut result)?);
        assert!(result.is_empty());

        let mut current = stale;
        current[8..12].copy_from_slice(&0u32.to_ne_bytes());
        stale[4..6].copy_from_slice(&(libc::NLMSG_ERROR as u16).to_ne_bytes());
        stale[16..20].copy_from_slice(&(-libc::EBUSY).to_ne_bytes());
        assert!(parse(
            &[stale, current].concat(),
            32,
            0,
            Reply::Query,
            &mut result
        )?);
        assert_eq!(result, current[20..]);
        assert!(parse(&stale[..23], 32, 0, Reply::Query, &mut result).is_err());
        Ok(())
    }

    #[test]
    fn feedback_group_uses_the_advertised_mlme_id() {
        let mut groups = Attributes::default();
        for (i, name) in [(1, b"scan\0"), (2, b"mlme\0")] {
            let mut group = Attributes::default();
            group.put(1, name);
            group.number(2, i * 55);
            groups.put(i as u16, group.bytes());
        }
        let mut family = Attributes::default();
        assert_eq!(group_id(family.bytes(), b"mlme\0"), None);
        family.put(libc::CTRL_ATTR_MCAST_GROUPS as u16, groups.bytes());
        assert_eq!(group_id(family.bytes(), b"mlme\0"), Some(110));
        assert_eq!(group_id(family.bytes(), b"scan\0"), Some(55));
    }

    #[test]
    fn frame_submission_needs_a_matching_kernel_cookie() -> io::Result<()> {
        let mut msg = [0; 32];
        msg[..4].copy_from_slice(&32u32.to_ne_bytes());
        msg[4..6].copy_from_slice(&42u16.to_ne_bytes());
        msg[8..12].copy_from_slice(&7u32.to_ne_bytes());
        msg[16] = FRAME;
        msg[20..22].copy_from_slice(&12u16.to_ne_bytes());
        msg[22..24].copy_from_slice(&COOKIE.to_ne_bytes());
        let cookie = 0xdead_beef_0000_0123u64.to_ne_bytes();
        msg[24..].copy_from_slice(&cookie);
        let mut result = Vec::new();
        assert!(parse(&msg, 42, 7, Reply::Frame, &mut result)?);
        assert_eq!(result, cookie);
        let submitted = |msg: &[u8]| parse(msg, 42, 7, Reply::Frame, &mut Vec::new());
        let mut duplicate = [msg.as_slice(), &msg[20..]].concat();
        duplicate[..4].copy_from_slice(&44u32.to_ne_bytes());
        assert!(submitted(&duplicate).is_err());
        for index in [16, 20, 22] {
            let mut bad = msg;
            bad[index] ^= 1;
            assert!(submitted(&bad).is_err());
        }
        msg[8..12].copy_from_slice(&6u32.to_ne_bytes());
        assert!(!submitted(&msg)?);
        Ok(())
    }

    #[test]
    fn multipart_replies_require_completion_and_consistency() {
        let mut msg = [0; 24];
        msg[..4].copy_from_slice(&24u32.to_ne_bytes());
        msg[4..6].copy_from_slice(&32u16.to_ne_bytes());
        msg[8..12].copy_from_slice(&9u32.to_ne_bytes());
        msg[20..].copy_from_slice(&[4, 0, 1, 0]);
        let mut result = Vec::new();
        assert!(!parse(&msg.repeat(2), 32, 9, Reply::Dump, &mut result).unwrap());
        assert_eq!(result, msg[20..].repeat(2));
        assert!(parse(&msg[..23], 32, 9, Reply::Dump, &mut result).is_err());
        msg[4..6].copy_from_slice(&(libc::NLMSG_DONE as u16).to_ne_bytes());
        assert!(parse(&msg, 32, 9, Reply::Dump, &mut result).unwrap());
        msg[6..8].copy_from_slice(&(libc::NLM_F_DUMP_INTR as u16).to_ne_bytes());
        assert!(parse(&msg, 32, 9, Reply::Dump, &mut result).is_err());
    }
}
