//! A bounded, same-user command channel per attached accessory.
use nix::{
    sys::socket::{getsockopt, sockopt::PeerCredentials},
    unistd::Uid,
};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    time::{Duration, Instant},
};

pub fn id(slot: u8, index: u8) -> String {
    format!("{}.{slot}.{index}", std::process::id())
}

fn address(id: &str) -> io::Result<SocketAddr> {
    if id.is_empty() || id.len() > 42 || !id.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err(io::Error::other("expected PID.SLOT.INDEX"));
    }
    SocketAddr::from_abstract_name(format!("xax.gip.{id}"))
}
fn same_user(stream: &UnixStream) -> io::Result<bool> {
    Ok(getsockopt(stream, PeerCredentials)?.uid() == Uid::effective().as_raw())
}
pub fn command(id: &str, args: &[String]) -> io::Result<()> {
    let mut s = UnixStream::connect_addr(&address(id)?)?;
    if !same_user(&s)? {
        return Err(io::Error::other("driver runs under another user"));
    }
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.write_all(args.join(" ").as_bytes())?;
    s.shutdown(Shutdown::Write)?;
    let mut reply = String::new();
    s.take(2048).read_to_string(&mut reply)?;
    let text = reply.strip_prefix("OK ").ok_or_else(|| {
        io::Error::other(
            reply
                .strip_prefix("ERR ")
                .unwrap_or("incomplete control reply"),
        )
    })?;
    println!("{text}");
    Ok(())
}
pub struct Server {
    listener: UnixListener,
    peer: Option<(UnixStream, Vec<u8>, Instant)>,
}
impl Server {
    pub fn new(id: &str) -> io::Result<Self> {
        let listener = UnixListener::bind_addr(&address(id)?)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            peer: None,
        })
    }
    pub fn poll(&mut self, now: Instant) -> io::Result<Option<(UnixStream, String)>> {
        if self.peer.is_none() {
            let (s, _) = match self.listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            };
            if !same_user(&s)? {
                return Ok(None);
            }
            s.set_nonblocking(true)?;
            self.peer = Some((s, Vec::new(), now + Duration::from_secs(1)));
        }
        let (s, data, due) = self.peer.as_mut().unwrap();
        let mut buf = [0; 256];
        match s.read(&mut buf) {
            Ok(0) => {
                let (s, data, _) = self.peer.take().unwrap();
                return Ok(String::from_utf8(data).ok().map(|line| (s, line)));
            }
            Ok(n) => data.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => {
                self.peer = None;
                return Ok(None);
            }
        }
        if data.len() > 512 || now >= *due {
            self.peer = None
        }
        Ok(None)
    }
}
