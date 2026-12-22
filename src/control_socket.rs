//! Bounded local command channel for adapters and accessories.
use nix::{
    sys::socket::{getsockopt, sockopt::PeerCredentials},
    unistd::Uid,
};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream},
    },
    time::{Duration, Instant},
};

pub fn id(slot: u8, index: u8) -> String {
    format!("{}.{slot}.{index}", std::process::id())
}

// Serialize the BSSID across USB, native Wi-Fi and read-only saved sessions.
// This socket is released by the kernel even on a forced service stop.
pub fn reserve(mac: crate::wire::Mac) -> io::Result<UnixDatagram> {
    let name = format!("xax.radio.{}", crate::hex(&mac));
    let address = SocketAddr::from_abstract_name(name)?;
    // Either systemd service can see a hotplug before the outgoing session
    // releases the saved identity. Allow its watcher time to close the AP.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match UnixDatagram::bind_addr(&address) {
            Ok(socket) => return Ok(socket),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("cannot reserve the controller profile: {e}"),
                ));
            }
        }
    }
}

pub fn adapter(port: &str) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("xax.adapter.{port}"))
}

pub fn accessory(id: &str) -> io::Result<SocketAddr> {
    if id.is_empty() || id.len() > 42 || !id.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err(io::Error::other("expected PID.SLOT.INDEX"));
    }
    SocketAddr::from_abstract_name(format!("xax.gip.{id}"))
}

pub fn trusted_driver(driver: Uid) -> bool {
    driver.is_root() || driver == Uid::effective()
}

fn may_control(driver: Uid, peer: Uid, active_user: impl FnOnce() -> Option<Uid>) -> bool {
    peer == driver || (driver.is_root() && active_user() == Some(peer))
}

pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<Uid> {
    Ok(Uid::from_raw(getsockopt(stream, PeerCredentials)?.uid()))
}

fn authorized(stream: &UnixStream) -> io::Result<bool> {
    Ok(may_control(
        Uid::effective(),
        peer_uid(stream)?,
        crate::logind::active_user,
    ))
}

const DENIED: &str = "controls require the driver account or the active local user on seat0";
const MAX_REQUEST: usize = 512;

pub fn command(address: SocketAddr, command: &str) -> io::Result<()> {
    println!("{}", request(address, command)?);
    Ok(())
}

pub fn request(address: SocketAddr, request: &str) -> io::Result<String> {
    let mut s = UnixStream::connect_addr(&address)?;
    if !trusted_driver(peer_uid(&s)?) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted control socket owner",
        ));
    }
    // The invitation can arrive at the end of the 60-second scan and
    // has its own 60-second deadline. Other commands reply immediately.
    let waiting = request == "pair --wait";
    let timeout = if waiting { 125 } else { 2 };
    s.set_read_timeout(Some(Duration::from_secs(timeout)))?;
    s.write_all(request.as_bytes())?;
    s.shutdown(Shutdown::Write)?;
    if waiting {
        let suffix = address
            .as_abstract_name()
            .and_then(|s| s.strip_prefix(b"xax.adapter."))
            .and_then(|s| std::str::from_utf8(s).ok())
            .filter(|p| crate::session::wifi::port(p))
            .map(|p| format!(" --port {p}"))
            .unwrap_or_default();
        if suffix.is_empty() {
            eprintln!("Hold the device's pairing button. Run xax pair --stop to cancel.");
        } else {
            eprintln!(
                "Power on the controller normally, then hold its pairing button until it flashes rapidly. Run xax pair --stop{suffix} to cancel."
            );
        }
    }
    let mut reply = String::new();
    let mut reader = BufReader::new(s.take(128 * 1024));
    if waiting {
        // Pairing can require a decision while this command is still waiting.
        // Print progress as it arrives, preserving the final OK/ERR response.
        loop {
            reader.read_line(&mut reply)?;
            let Some(info) = reply.strip_prefix("INFO ") else {
                break;
            };
            eprint!("{info}");
            reply.clear();
        }
    }
    reader.read_to_string(&mut reply)?;
    if reader.get_ref().limit() == 0 {
        return Err(io::Error::other("control reply too large"));
    }
    let text = reply.strip_prefix("OK ").ok_or_else(|| {
        io::Error::other(
            reply
                .strip_prefix("ERR ")
                .unwrap_or("incomplete control reply"),
        )
    })?;
    Ok(text.to_owned())
}
pub fn reply(mut peer: impl Write, result: io::Result<String>) {
    let message = match result {
        Ok(text) => format!("OK {text}"),
        Err(e) => format!("ERR {e}"),
    };
    let _ = peer.write_all(message.as_bytes());
}

pub struct Server {
    listener: UnixListener,
    peer: Option<(UnixStream, Vec<u8>, Instant)>,
}
impl Server {
    pub fn new(address: SocketAddr) -> io::Result<Self> {
        let listener = UnixListener::bind_addr(&address)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            peer: None,
        })
    }
    pub fn poll(&mut self, now: Instant) -> io::Result<Option<(UnixStream, String)>> {
        let accepted = self.peer.is_none();
        let (mut peer, mut data, due) = if let Some(pending) = self.peer.take() {
            pending
        } else {
            let (peer, _) = match self.listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            };
            peer.set_nonblocking(true)?;
            (peer, Vec::new(), now + Duration::from_secs(1))
        };
        if now >= due {
            return Ok(None);
        }
        // Drain a complete short command in one poll. A partial command
        // must pass authorization again at dispatch after a seat switch.
        let complete = match (&mut peer)
            .take((MAX_REQUEST + 1 - data.len()) as u64)
            .read_to_end(&mut data)
        {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            Err(_) => return Ok(None),
        };
        if data.len() > MAX_REQUEST {
            return Ok(None);
        }
        if (accepted || complete) && !authorized(&peer)? {
            reply(peer, Err(io::Error::other(DENIED)));
            return Ok(None);
        }
        if complete {
            return Ok(String::from_utf8(data).ok().map(|line| (peer, line)));
        }
        self.peer = Some((peer, data, due));
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Linux abstract Unix sockets"]
    fn linux_status_radio_identity_has_one_owner_until_release() -> io::Result<()> {
        let [a, b, c, d] = std::process::id().to_le_bytes();
        let address = [0x62, 0x45, a, b, c, d];
        let lock = reserve(address)?;
        assert_eq!(
            reserve(address).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
        let other = reserve([0x62, 0x46, a, b, c, d])?;
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(lock);
        });
        let again = reserve(address)?;
        release.join().unwrap();
        drop((other, again));
        Ok(())
    }

    #[test]
    fn root_driver_accepts_only_its_owner_and_active_local_account() {
        let root = Uid::from_raw(0);
        let user = Uid::from_raw(1000);
        let other = Uid::from_raw(1001);
        let no_lookup = || panic!("unexpected seat lookup");
        assert!(may_control(root, root, no_lookup));
        assert!(may_control(user, user, no_lookup));
        assert!(!may_control(user, other, no_lookup));
        assert!(!may_control(user, root, no_lookup));
        assert!(may_control(root, user, || Some(user)));
        assert!(!may_control(root, user, || Some(other)));
        assert!(!may_control(root, user, || None));
        assert!(trusted_driver(root));
        assert!(trusted_driver(Uid::effective()));
        assert!(!trusted_driver(if Uid::effective() == user {
            other
        } else {
            user
        }));
    }

    #[test]
    #[ignore = "requires Linux abstract Unix sockets"]
    fn linux_status_control_request_bounds() -> io::Result<()> {
        let address = adapter(&format!("bounds-{}", std::process::id()))?;
        let mut server = Server::new(address.clone())?;
        let now = Instant::now();
        let mut client = UnixStream::connect_addr(&address)?;
        client.write_all(b"rumble ")?;
        assert!(server.poll(now)?.is_none());
        client.write_all(b"off")?;
        client.shutdown(Shutdown::Write)?;
        assert_eq!(server.poll(now)?.unwrap().1, "rumble off");

        let mut client = UnixStream::connect_addr(&address)?;
        client.write_all(&[b'x'; MAX_REQUEST + 1])?;
        client.shutdown(Shutdown::Write)?;
        assert!(server.poll(now)?.is_none());
        assert!(server.peer.is_none());

        let mut client = UnixStream::connect_addr(&address)?;
        client.write_all(b"pair")?;
        assert!(server.poll(now)?.is_none());
        client.shutdown(Shutdown::Write)?;
        assert!(server.poll(now + Duration::from_secs(1))?.is_none());
        assert!(server.peer.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires a non-root account active on the local seat"]
    fn linux_active_seat_can_control_root_driver() -> io::Result<()> {
        let (peer, _client) = UnixStream::pair()?;
        let uid = peer_uid(&peer)?;
        assert!(!uid.is_root());
        assert!(may_control(
            Uid::from_raw(0),
            uid,
            crate::logind::active_user
        ));
        Ok(())
    }
}
