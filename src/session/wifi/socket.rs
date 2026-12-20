//! Nonblocking descriptors for controller traffic and optional TX status. The receive
//! filter runs before queuing, including when sharing a busy Wi-Fi channel.
use super::{Air, feedback, interface::Interfaces};
use crate::wire::Mac;
use nix::{
    errno::Errno,
    libc,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{self, AddressFamily, MsgFlags, SockFlag, SockType},
};
use std::{
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    time::Duration,
};

pub(super) struct Socket {
    fd: OwnedFd,
    pub interfaces: Interfaces,
}

pub(super) enum Input {
    Monitor(usize),
    Status(feedback::Report),
}

fn receive_filter(fd: &OwnedFd, mac: Mac) -> io::Result<()> {
    use libc::{
        BPF_ABS, BPF_B, BPF_H, BPF_IND, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_MISC,
        BPF_RET, BPF_TAX, BPF_W,
    };
    let op = |code: u32, k, jf| libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    };
    // X = radiotap length (little endian, restricted to <=255 bytes).
    // Only accept traffic addressed to the Xbox AP, plus kernel TX status
    // for management and identification from that AP.
    let first = u32::from_be_bytes(mac[..4].try_into().unwrap());
    let last = u16::from_be_bytes([mac[4], mac[5]]).into();
    let accept = op(BPF_RET | BPF_K, u32::MAX, 0);
    let mut filter = [
        op(BPF_LD | BPF_B | BPF_ABS, 3, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0, 21),
        op(BPF_LD | BPF_B | BPF_ABS, 2, 0),
        op(BPF_MISC | BPF_TAX, 0, 0),
        op(BPF_LD | BPF_W | BPF_IND, 4, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, first, 3),
        op(BPF_LD | BPF_H | BPF_IND, 8, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, last, 1),
        accept,
        // Bit 15 indicates radiotap TX flags. Check the sender before
        // looking for management replies or a cleartext GIP Identify.
        op(BPF_LD | BPF_B | BPF_ABS, 5, 0),
        op(BPF_JMP | BPF_JSET | BPF_K, 0x80, 12),
        op(BPF_LD | BPF_W | BPF_IND, 10, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, first, 10),
        op(BPF_LD | BPF_H | BPF_IND, 14, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, last, 8),
        op(BPF_LD | BPF_B | BPF_IND, 0, 0),
        op(BPF_JMP | BPF_JSET | BPF_K, 0x0c, 5),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0x88, 5),
        op(BPF_LD | BPF_B | BPF_IND, 1, 0),
        libc::sock_filter {
            jt: 3,
            ..op(BPF_JMP | BPF_JSET | BPF_K, 0x40, 0)
        },
        op(BPF_LD | BPF_H | BPF_IND, 26, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, 0x0420, 1),
        accept,
        op(BPF_RET | BPF_K, 0, 0),
    ];
    attach_filter(fd, &mut filter)
}

pub(super) fn attach_filter(fd: &OwnedFd, filter: &mut [libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: Linux copies the program and all instructions within setsockopt.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            std::ptr::from_ref(&program).cast(),
            size_of_val(&program) as _,
        )
    })?;
    Ok(())
}

impl Socket {
    pub fn bind(interfaces: Interfaces, mac: Mac) -> io::Result<Self> {
        let fd = Self::monitor_fd(interfaces.monitor, mac)?;
        // Only Xax's monitor socket bypasses software queueing, including
        // the pairing retry. The station's network qdisc stays unchanged.
        let enabled = 1i32;
        // SAFETY: setsockopt copies this integer before returning.
        Errno::result(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_PACKET,
                libc::PACKET_QDISC_BYPASS,
                std::ptr::from_ref(&enabled).cast(),
                size_of_val(&enabled) as _,
            )
        })?;
        Ok(Self { fd, interfaces })
    }

    pub(super) fn monitor_fd(monitor: u32, mac: Mac) -> io::Result<OwnedFd> {
        Self::filtered_fd(monitor, |fd| receive_filter(fd, mac))
    }

    pub(super) fn filtered_fd(
        monitor: u32,
        filter: impl FnOnce(&OwnedFd) -> io::Result<()>,
    ) -> io::Result<OwnedFd> {
        // Protocol zero receives nothing until the filter and bind are in place.
        let fd = socket::socket(
            AddressFamily::Packet,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )?;
        filter(&fd)?;
        let addr = libc::sockaddr_ll {
            sll_family: libc::AF_PACKET as u16,
            sll_protocol: (libc::ETH_P_ALL as u16).to_be(),
            sll_ifindex: monitor as i32,
            sll_hatype: 0,
            sll_pkttype: 0,
            sll_halen: 0,
            sll_addr: [0; 8],
        };
        // SAFETY: addr is an initialized sockaddr_ll with its exact ABI length.
        Errno::result(unsafe {
            libc::bind(
                fd.as_raw_fd(),
                std::ptr::from_ref(&addr).cast(),
                size_of_val(&addr) as _,
            )
        })?;
        Ok(fd)
    }

    pub fn read(&self, buf: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        Self::read_fd(&self.fd, buf, timeout)
    }

    pub fn read_input(&self, buf: &mut [u8], timeout: Duration) -> io::Result<Option<Input>> {
        let Some(status) = &self.interfaces.feedback else {
            return Ok(self.read(buf, timeout)?.map(Input::Monitor));
        };
        let mut fds = [
            PollFd::new(self.fd.as_fd(), PollFlags::POLLIN),
            PollFd::new(status.fd.as_fd(), PollFlags::POLLIN),
        ];
        if !Self::ready(&mut fds, timeout)? {
            return Ok(None);
        }
        // A poll or packet on the monitor always gets the first window.
        // Read at most one datagram before servicing timers and commands.
        if fds[0].any().unwrap_or(false) {
            return Ok(Self::receive(&self.fd, buf)?.map(Input::Monitor));
        }
        Ok(status.receive(buf).map(Input::Status))
    }

    pub(super) fn read_fd(
        fd: &OwnedFd,
        buf: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<usize>> {
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        if !Self::ready(&mut fds, timeout)? {
            return Ok(None);
        }
        Self::receive(fd, buf)
    }

    fn ready(fds: &mut [PollFd<'_>], timeout: Duration) -> io::Result<bool> {
        match poll(
            fds,
            PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX),
        ) {
            Ok(0) | Err(Errno::EINTR) => Ok(false),
            Err(e) => Err(e.into()),
            Ok(_)
                if fds[0].any().unwrap_or(true)
                    && !fds[0]
                        .revents()
                        .is_some_and(|p| p.contains(PollFlags::POLLIN)) =>
            {
                Err(io::Error::other("Xbox Wi-Fi interface stopped"))
            }
            Ok(_) => Ok(true),
        }
    }

    fn receive(fd: &OwnedFd, buf: &mut [u8]) -> io::Result<Option<usize>> {
        match socket::recv(fd.as_raw_fd(), buf, MsgFlags::MSG_TRUNC) {
            Ok(n) => Ok((n > 0 && n <= buf.len()).then_some(n)),
            Err(Errno::EAGAIN | Errno::EINTR) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

// Preserve sequence and ordering on both paths. During setup use
// the basic OFDM rate (12 half-Mbit units) for the short exchanges including
// encrypted Identify. Keep the measured HT20 rate for play.
fn radiotap(setup: bool) -> &'static [u8] {
    if setup {
        &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x30, 0]
    } else {
        &[0, 0, 13, 0, 0, 0x80, 8, 0, 0x30, 0, 7, 0, 6]
    }
}

// One management retry at the advertised 6 Mb/s basic rate. Request
// ordering, but leave ACKs and the AP management sequence to mac80211.
const PAIR_RADIOTAP: &[u8] = &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x20, 0];

fn send_monitor(fd: &OwnedFd, rt: &[u8], frame: &[u8]) -> io::Result<()> {
    let mut packet = [0u8; 4096];
    if frame.len() > packet.len() - rt.len() {
        return Err(io::Error::other("oversized Xbox frame"));
    }
    let data = &mut packet[..rt.len() + frame.len()];
    data[..rt.len()].copy_from_slice(rt);
    data[rt.len()..].copy_from_slice(frame);
    if socket::send(fd.as_raw_fd(), data, MsgFlags::empty())? != data.len() {
        return Err(io::Error::other("short Xbox Wi-Fi write"));
    }
    Ok(())
}

impl Air for Socket {
    fn beacon(&self, pairing: bool) -> io::Result<()> {
        self.interfaces.pairing(pairing)
    }

    fn tune(&self, channel: u8, pairing: bool) -> io::Result<()> {
        self.interfaces.tune(channel, pairing)
    }

    fn pairing_station(&self, peer: Mac, add: bool) -> io::Result<()> {
        self.interfaces.pairing_station(peer, add)
    }

    fn retry_pairing(&self, frame: &[u8]) -> io::Result<()> {
        send_monitor(&self.fd, PAIR_RADIOTAP, frame)
    }

    fn management(&self, frame: &[u8]) -> io::Result<u64> {
        self.interfaces.management(frame)
    }

    fn transmit(&self, frame: &[u8], setup: bool) -> io::Result<()> {
        send_monitor(&self.fd, radiotap(setup), frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{self, tests::AP};
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn pairing_retry_uses_ap_address_and_cannot_acknowledge_itself() {
        use super::super::frames;
        let peer = [0x7e, 0x02, 3, 4, 5, 6];
        let frame = wire::frame(0x70, AP, peer, &wire::PAIR_RESPONSE);
        let mut bytes = [PAIR_RADIOTAP, &frame].concat();
        let packet = &mut bytes[..];
        assert_eq!(&packet[..12], &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x20, 0]);
        assert_eq!(&packet[12..], frame);
        assert!(frames::parse(packet, AP).is_none());
        packet[10] = 8; // an explicit no-ACK request cannot confirm delivery
        assert!(frames::parse(packet, AP).is_none());
    }

    #[test]
    fn setup_selects_the_basic_rate_only_until_input_is_ready() {
        let startup = radiotap(true);
        assert_eq!(startup.len(), usize::from(startup[2]));
        assert_eq!(&startup[4..], &[4, 0x80, 0, 0, 12, 0, 0x30, 0]);
        let playing = radiotap(false);
        assert_eq!(playing.len(), usize::from(playing[2]));
        assert_eq!(&playing[4..], &[0, 0x80, 8, 0, 0x30, 0, 7, 0, 6]);
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_keeps_only_controller_traffic_and_own_management_status() -> io::Result<()>
    {
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd = OwnedFd::from(rx);
        receive_filter(&fd, AP)?;
        let rx = UnixDatagram::from(fd);
        let other = [2; 6];
        let reply = wire::frame(0x70, AP, other, &wire::PAIR_RESPONSE);
        send_monitor(&tx.try_clone()?.into(), PAIR_RADIOTAP, &reply)?;
        let mut buffer = [0; 128];
        let n = rx.recv(&mut buffer)?;
        assert_eq!(&buffer[..n], [PAIR_RADIOTAP, &reply].concat());
        for (src, dst, kind, status, expected) in [
            (other, AP, 0x70, false, true),
            (other, AP, 0x4188, false, true),
            (other, other, 0x4188, false, false),
            (AP, other, 0x70, true, true),
            (other, other, 0x70, true, false),
            (AP, other, 0x70, false, false),
            (AP, other, 0x4288, true, false),
            (AP, other, 0x0288, true, true),
            (AP, other, 0x0288, false, false),
        ] {
            let mut data = vec![
                0,
                0,
                12,
                0,
                0,
                if status { 128 } else { 0 },
                0,
                0,
                0,
                0,
                0,
                0,
            ];
            data.extend(wire::frame(kind, src, dst, &[0, 0, 4, 0x20, 1, 0]));
            tx.send(&data)?;
            let read = rx.recv(&mut [0; 128]);
            if expected {
                assert_eq!(read?, data.len());
            } else {
                assert_eq!(read.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            }
        }
        Ok(())
    }
}
