// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Connecting requests one snapshot. SOCK_SEQPACKET preserves the complete
//! reply without framing, partial-write state or commands entering the driver.
use super::Snapshot;
use nix::{
    poll::{PollFd, PollFlags, poll},
    sys::socket::{
        self, AddressFamily, Backlog, MsgFlags, SockFlag, SockType, UnixAddr,
        sockopt::PeerCredentials,
    },
    unistd::Uid,
};
use std::{
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    time::{Duration, Instant},
};

// Leave room for all 16 histories and seven named accessories per slot
// within a single Linux Unix-domain packet.
pub(super) const LIMIT: usize = 160 * 1024;
const FLAGS: SockFlag = SockFlag::SOCK_NONBLOCK.union(SockFlag::SOCK_CLOEXEC);

fn open(port: &str) -> io::Result<(OwnedFd, UnixAddr)> {
    let address = UnixAddr::new_abstract(format!("xax.status.{port}").as_bytes())?;
    Ok((
        socket::socket(AddressFamily::Unix, SockType::SeqPacket, FLAGS, None)?,
        address,
    ))
}

pub struct Server {
    listener: OwnedFd,
    next: Instant,
}

impl Server {
    // A passive observer needs exclusive use of the card without
    // advertising a session or accepting status clients.
    pub(crate) fn reserve(port: &str) -> io::Result<OwnedFd> {
        let (listener, address) = open(port)?;
        socket::bind(listener.as_raw_fd(), &address)?;
        Ok(listener)
    }

    pub fn bind(port: &str) -> io::Result<Self> {
        let listener = Self::reserve(port)?;
        socket::listen(&listener, Backlog::new(16)?)?;
        Ok(Self {
            listener,
            next: Instant::now(),
        })
    }

    // The automatic watcher and live session take turns serving the same
    // listener. A handoff never releases the port or drops queued readers.
    pub(crate) fn share(&self) -> io::Result<Self> {
        Ok(Self {
            listener: self.listener.try_clone()?,
            next: Instant::now(),
        })
    }

    pub(crate) fn ready(&self) -> io::Result<bool> {
        // Respect the same response budget as the packet loop without
        // spinning on a queued reader or sleeping under the handoff lock.
        std::thread::sleep(self.next.saturating_duration_since(Instant::now()));
        Ok(poll(
            &mut [PollFd::new(self.listener.as_fd(), PollFlags::POLLIN)],
            100u16,
        )? > 0)
    }

    // Bound work even under load. A slow or disconnected reader cannot
    // stall the radio loop or turn a status error into a session failure.
    pub fn poll(&mut self, now: Instant, snapshot: impl FnOnce() -> Snapshot) {
        if now < self.next {
            return;
        }
        self.next = now + Duration::from_millis(25);
        if let Ok(peer) = socket::accept4(&self.listener, FLAGS)
            && let Ok(bytes) = serde_json::to_vec(&snapshot())
            && bytes.len() <= LIMIT
        {
            let _ = socket::send(peer.as_raw_fd(), &bytes, MsgFlags::MSG_NOSIGNAL);
        }
    }
}

pub fn read(port: &str) -> io::Result<Snapshot> {
    let (fd, address) = open(port)?;
    socket::connect(fd.as_raw_fd(), &address)?;
    let uid = Uid::from_raw(socket::getsockopt(&fd, PeerCredentials)?.uid());
    if !crate::control_socket::trusted_driver(uid) {
        return Err(io::Error::other("Untrusted status socket owner"));
    }
    if poll(&mut [PollFd::new(fd.as_fd(), PollFlags::POLLIN)], 500u16)? == 0 {
        return Err(io::ErrorKind::TimedOut.into());
    }
    let mut bytes = vec![0; LIMIT];
    let n = socket::recv(fd.as_raw_fd(), &mut bytes, MsgFlags::empty())?;
    Ok(serde_json::from_slice(&bytes[..n])?)
}
