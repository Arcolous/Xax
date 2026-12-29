// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Move only neutral uinput handles between exclusive owners of the same
//! radio profile. Active controllers write directly to uinput as usual.
use super::{Bond, Identity, MAX_SLOTS, Mac, PausedPad, Session, Wireless};
use crate::gamepad::{Pad, Parked};
use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
    sys::{
        socket::{
            self, AddressFamily, Backlog, ControlMessage, ControlMessageOwned, MsgFlags, SockFlag,
            SockType, UnixAddr, sockopt,
        },
        time::{TimeVal, TimeValLike},
    },
    time::ClockId,
    unistd::Uid,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{self, IoSlice, IoSliceMut},
    os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd},
    path::Path,
    time::{Duration, Instant},
};

pub(super) const GRACE: Duration = Duration::from_secs(30);
pub(super) const WIFI_HANDOFF: Duration = Duration::from_secs(60);
const DIRECTORY: &str = "/run/xax-gamepads";

#[derive(Serialize, Deserialize)]
struct Player {
    mac: Mac,
    slot: u8,
    bond: Bond,
    identity: Identity,
    nickname: Option<String>,
    // Linux monotonic time is shared across processes and pauses in suspend.
    expires: i64,
}

impl Player {
    fn remaining(&self, now: i64) -> Option<Duration> {
        let ns = self.expires.saturating_sub(now);
        (1..=WIFI_HANDOFF.as_nanos() as i64)
            .contains(&ns)
            .then(|| Duration::from_nanos(ns as u64))
    }
}

struct Held {
    player: Player,
    pad: Pad,
}

fn clock() -> io::Result<i64> {
    Ok(ClockId::CLOCK_MONOTONIC.now()?.num_nanoseconds())
}

impl<R: Wireless> Session<'_, R> {
    fn release_pads(&mut self, grace: Duration) -> io::Result<Vec<Held>> {
        // Sample the two clocks in opposite order on receipt. Time spent
        // converting or moving a handle can only shorten its remaining life.
        let epoch = clock()?;
        let now = Instant::now();
        // Also carry already-paused players and incomplete rejoins. Neither
        // a failed handshake nor a second switch renews their deadline.
        for (&slot, client) in &mut self.clients.0 {
            if client.link == super::Link::Encrypted
                && let Some(ep) = client.endpoints.get_mut(&0)
                && let Some(pad) = PausedPad::take(ep, now, grace)
            {
                self.reconnects.lost(client.mac, slot, Some(pad));
            }
        }
        let mut held = Vec::new();
        for peer in self.reconnects.0.drain(..) {
            let (Some(bond), Some(mut paused)) = (self.bonds.credential(peer.mac), peer.pad) else {
                continue;
            };
            if now >= paused.until || paused.pad.feedback(false).is_err() {
                continue;
            }
            held.push(Held {
                player: Player {
                    mac: peer.mac,
                    slot: peer.slot,
                    bond,
                    identity: paused.identity,
                    nickname: paused.input_nickname,
                    expires: epoch + (paused.until - now).as_nanos() as i64,
                },
                pad: paused.pad,
            });
        }
        Ok(held)
    }

    fn accept_pads(&mut self, held: Vec<Held>) -> io::Result<()> {
        let now = Instant::now();
        let epoch = clock()?;
        for Held { player, pad } in held {
            let Some(remaining) = player.remaining(epoch) else {
                continue;
            };
            if self.bonds.credential(player.mac) != Some(player.bond)
                || self.bonds.nickname(player.mac) != player.nickname.as_deref()
            {
                continue;
            }
            // The normal rejoin path still requires a fresh authenticated
            // link, matching Hello and protected metadata before any input.
            self.reconnects.lost(
                player.mac,
                player.slot,
                Some(Box::new(PausedPad {
                    identity: player.identity,
                    input_nickname: player.nickname,
                    pad,
                    until: now + remaining,
                })),
            );
        }
        Ok(())
    }

    pub(super) fn resume_gamepads(&mut self, radio: Mac) {
        if let Err(e) = exchange(radio, &[]).and_then(|pads| self.accept_pads(pads)) {
            eprintln!("Could not retrieve gamepads for reconnect: {e}");
        }
    }

    pub(super) fn park_gamepads(&mut self, radio: Mac, grace: Duration) {
        if let Err(e) = self.release_pads(grace).and_then(|pads| {
            if !pads.is_empty() {
                exchange(radio, &pads)?;
            }
            Ok(())
        }) {
            eprintln!("Could not keep gamepads for reconnect: {e}");
        }
    }
}

// One SOCK_SEQPACKET record keeps the descriptors and their descriptions
// together. A request without devices collects the previous owner's pads.
fn send(peer: &OwnedFd, radio: Mac, pads: &[Held]) -> io::Result<()> {
    let mut records = Vec::new();
    let mut fds = Vec::new();
    for held in pads {
        records.push((&held.player, held.pad.parked()));
        fds.push(held.pad.device_fd()?.as_raw_fd());
    }
    let data = serde_json::to_vec(&(radio, records))?;
    let rights = [ControlMessage::ScmRights(&fds)];
    let n = socket::sendmsg::<()>(
        peer.as_raw_fd(),
        &[IoSlice::new(&data)],
        if fds.is_empty() { &[] } else { &rights },
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    if n != data.len() {
        return Err(io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

fn receive(peer: &OwnedFd) -> io::Result<(Mac, Vec<Held>)> {
    let mut data = [0; 32768];
    // Allow for Linux's full SCM_MAX_FD so even malformed records can be
    // rejected after taking ownership of every received descriptor.
    let mut control = nix::cmsg_space!([RawFd; 253]);
    let mut iov = [IoSliceMut::new(&mut data)];
    let msg = socket::recvmsg::<()>(
        peer.as_raw_fd(),
        &mut iov,
        Some(&mut control),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )?;
    let mut fds = Vec::new();
    for cmsg in msg.cmsgs()? {
        if let ControlMessageOwned::ScmRights(rights) = cmsg {
            // SAFETY: recvmsg installed each descriptor in this process once.
            fds.extend(
                rights
                    .into_iter()
                    .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            );
        }
    }
    if msg.flags.contains(MsgFlags::MSG_TRUNC) || fds.len() > usize::from(MAX_SLOTS) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let n = msg.bytes;
    let (radio, records): (Mac, Vec<(Player, Parked)>) = serde_json::from_slice(&data[..n])?;
    if records.len() != fds.len() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut pads = Vec::new();
    for ((player, state), fd) in records.into_iter().zip(fds) {
        if !(1..=MAX_SLOTS).contains(&player.slot)
            || pads.iter().any(|p: &Held| p.player.mac == player.mac)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        pads.push(Held {
            player,
            pad: state.resume(fd)?,
        });
    }
    Ok((radio, pads))
}

fn socket() -> io::Result<OwnedFd> {
    Ok(socket::socket(
        AddressFamily::Unix,
        SockType::SeqPacket,
        SockFlag::SOCK_CLOEXEC,
        None,
    )?)
}

fn address() -> io::Result<UnixAddr> {
    if Uid::effective().is_root() && Path::new(DIRECTORY).is_dir() {
        return Ok(UnixAddr::new(&Path::new(DIRECTORY).join("hold"))?);
    }
    Ok(UnixAddr::new_abstract(
        format!("xax.gamepads.{}", Uid::effective()).as_bytes(),
    )?)
}

fn check_peer(peer: &OwnedFd) -> io::Result<()> {
    if socket::getsockopt(peer, sockopt::PeerCredentials)?.uid() != Uid::effective().as_raw() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let timeout = TimeVal::milliseconds(250);
    socket::setsockopt(peer, sockopt::ReceiveTimeout, &timeout)?;
    socket::setsockopt(peer, sockopt::SendTimeout, &timeout)?;
    Ok(())
}

fn exchange(radio: Mac, pads: &[Held]) -> io::Result<Vec<Held>> {
    let peer = socket()?;
    socket::setsockopt(&peer, sockopt::SendTimeout, &TimeVal::milliseconds(250))?;
    socket::connect(peer.as_raw_fd(), &address()?)?;
    check_peer(&peer)?;
    send(&peer, radio, pads)?;
    let (owner, reply) = receive(&peer)?;
    if owner != radio || (!pads.is_empty() && !reply.is_empty()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(reply)
}

#[derive(Default)]
struct Store(BTreeMap<Mac, Vec<Held>>);

impl Store {
    // Sleep until a driver connects, a game sends feedback, or the earliest
    // controller expires. There is no periodic wakeup for an idle gamepad.
    fn wait(&self, listener: &OwnedFd) -> io::Result<bool> {
        let now = clock()?;
        let mut fds = vec![PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
        let mut timeout: Option<u16> = None;
        for held in self.0.values().flatten() {
            let Some(left) = held.player.remaining(now) else {
                return Ok(false);
            };
            let ms = left.as_nanos().div_ceil(1_000_000) as u16;
            timeout = Some(timeout.map_or(ms, |t| t.min(ms)));
            fds.push(PollFd::new(
                held.pad.device_fd()?.as_fd(),
                PollFlags::POLLIN,
            ));
        }
        match poll(&mut fds, timeout) {
            Ok(_) => Ok(fds[0].any() == Some(true)),
            Err(Errno::EINTR) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn handle(&mut self, peer: OwnedFd) -> io::Result<()> {
        let (radio, pads) = receive(&peer)?;
        if pads.is_empty() {
            send(&peer, radio, self.0.get(&radio).map_or(&[], Vec::as_slice))?;
            self.0.remove(&radio);
        } else {
            self.0.insert(radio, pads);
            send(&peer, radio, &[])?;
        }
        Ok(())
    }

    fn service(&mut self, now: i64) {
        self.0.retain(|_, pads| {
            pads.retain_mut(|held| {
                held.player.remaining(now).is_some() && held.pad.feedback(false).is_ok()
            });
            !pads.is_empty()
        });
    }
}

fn listen(addr: UnixAddr) -> io::Result<OwnedFd> {
    let listener = socket()?;
    crate::set_nonblocking(&listener)?;
    socket::bind(listener.as_raw_fd(), &addr)?;
    socket::listen(&listener, Backlog::new(16)?)?;
    Ok(listener)
}

fn serve(listener: OwnedFd) -> io::Result<()> {
    let mut store = Store::default();
    loop {
        let ready = store.wait(&listener)?;
        store.service(clock()?);
        if ready {
            let peer = match socket::accept4(&listener, SockFlag::SOCK_CLOEXEC) {
                Err(Errno::EINTR | Errno::EAGAIN | Errno::ECONNABORTED) => continue,
                result => result?,
            };
            if let Err(e) = check_peer(&peer).and_then(|()| store.handle(peer)) {
                eprintln!("Gamepad handoff failed: {e}");
            }
        }
    }
}

pub(crate) fn hold() -> io::Result<()> {
    serve(listen(address()?)?)
}

// Without systemd the foreground watcher itself spans both radios.
pub(crate) fn foreground() -> io::Result<()> {
    let addr = address()?;
    if addr.as_abstract().is_some() {
        let listener = match listen(addr) {
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(()),
            result => result?,
        };
        std::thread::spawn(move || {
            if let Err(e) = serve(listener) {
                eprintln!("Gamepad holder stopped: {e}");
            }
        });
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
