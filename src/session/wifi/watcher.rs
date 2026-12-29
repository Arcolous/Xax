// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Own the automatic service's status port even between radio sessions.
//! Only the watcher or the live packet loop may grant a diagnostic pause.
use super::*;
use nix::{
    sys::socket::{self, AddressFamily, SockFlag, SockType, UnixAddr, sockopt::PeerCredentials},
    unistd::Uid,
};
use status::WifiState;
use std::{
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener, UnixStream},
    },
    sync::Mutex,
    thread,
};

enum Phase {
    Waiting(WifiState),
    Live,
    Done,
}

pub(super) struct Watcher {
    server: status::Server,
    phase: Arc<Mutex<Phase>>,
    responder: Option<thread::JoinHandle<()>>,
    pub diagnostics: Pause,
}

fn address(port: &str) -> String {
    format!("xax.diagnose.{port}")
}

fn owner(stream: &UnixStream) -> io::Result<i32> {
    let peer = socket::getsockopt(stream, PeerCredentials)?;
    if Uid::from_raw(peer.uid()) != Uid::effective() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(peer.pid())
}

// Only the exact systemd instance we inspected may stop itself. Confirm
// the offer before the watcher exits so a timed-out request is harmless.
pub(super) fn request_pause(port: &str, pid: i32) -> io::Result<()> {
    let fd = socket::socket(
        AddressFamily::Unix,
        SockType::Stream,
        SockFlag::SOCK_NONBLOCK | SockFlag::SOCK_CLOEXEC,
        None,
    )?;
    socket::connect(
        fd.as_raw_fd(),
        &UnixAddr::new_abstract(address(port).as_bytes())?,
    )?;
    let mut peer = UnixStream::from(fd);
    if owner(&peer)? != pid {
        return Err(io::Error::other(
            "Wi-Fi service changed during diagnostic setup",
        ));
    }
    peer.set_nonblocking(false)?;
    peer.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut response = [0];
    peer.read_exact(&mut response)?;
    match response[0] {
        1 => {
            peer.write_all(&[1])?;
            peer.read_exact(&mut response)?;
            if response == [1] {
                Ok(())
            } else {
                Err(io::ErrorKind::InvalidData.into())
            }
        }
        0 => Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            "wait for pairing or recovery to finish and turn off connected controllers before running diagnostics",
        )),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

impl Watcher {
    pub fn bind(port: &str) -> io::Result<Self> {
        let diagnostics = Pause::bind(port)?;
        let server = status::Server::bind(port)?;
        let mut idle = server.share()?;
        let phase = Arc::new(Mutex::new(Phase::Waiting(WifiState::Starting)));
        let state = phase.clone();
        let responder = thread::Builder::new()
            .name("xax-wifi-status".into())
            .spawn(move || {
                loop {
                    let live = match *state.lock().unwrap() {
                        Phase::Done => break,
                        Phase::Live => true,
                        Phase::Waiting(_) => false,
                    };
                    if live {
                        thread::park();
                        continue;
                    }
                    match idle.ready() {
                        Ok(true) => (),
                        Ok(false) => continue,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) => {
                            eprintln!("Wi-Fi status listener: {e}");
                            break;
                        }
                    }
                    // Check again after poll. Never publish an empty snapshot
                    // once the packet loop can accept a controller.
                    if let Phase::Waiting(current) = &*state.lock().unwrap() {
                        idle.poll(Instant::now(), || status::Snapshot {
                            driver_version: Some(crate::VERSION.into()),
                            wifi_service: Some(current.clone()),
                            ..Default::default()
                        });
                    }
                }
            })?;
        Ok(Self {
            server,
            phase,
            responder: Some(responder),
            diagnostics,
        })
    }

    pub fn publish(&self, state: WifiState) {
        *self.phase.lock().unwrap() = Phase::Waiting(state);
        self.responder.as_ref().unwrap().thread().unpark();
    }

    pub fn session(&self) -> io::Result<status::Server> {
        self.server.share()
    }

    pub fn live(&self) {
        *self.phase.lock().unwrap() = Phase::Live;
    }

    pub fn pause(&self, stop: &AtomicBool, busy: impl FnOnce() -> bool) -> bool {
        self.diagnostics.pause(stop, busy)
    }
}

pub(super) struct Pause(UnixListener);
impl Pause {
    pub fn bind(port: &str) -> io::Result<Self> {
        let listener = UnixListener::bind_addr(&SocketAddr::from_abstract_name(address(port))?)?;
        listener.set_nonblocking(true)?;
        Ok(Self(listener))
    }

    // Called only at a safe point in the owning loop. No new admission,
    // pairing or setup can start between the check and the service stop.
    pub fn pause(&self, stop: &AtomicBool, busy: impl FnOnce() -> bool) -> bool {
        let Ok((mut peer, _)) = self.0.accept() else {
            return false;
        };
        if owner(&peer).is_err() {
            return false;
        }
        if busy() || stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).is_dir() {
            let _ = peer.write_all(&[0]);
            return false;
        }
        // Only an idle service waits for confirmation. A client that simply
        // connects, disappears or stalls cannot hold the admission loop.
        let mut confirm = [0];
        if peer
            .set_read_timeout(Some(Duration::from_millis(250)))
            .is_err()
            || peer.write_all(&[1]).is_err()
            || peer.read_exact(&mut confirm).is_err()
            || confirm != [1]
            || peer.write_all(&[1]).is_err()
        {
            return false;
        }
        stop.store(true, Ordering::Relaxed);
        true
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        *self.phase.lock().unwrap() = Phase::Done;
        if let Some(worker) = self.responder.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Linux abstract Unix sockets"]
    fn linux_status_watcher_keeps_one_port_while_waiting_live_and_recovering() -> io::Result<()> {
        let port = format!("wifi:state{}", std::process::id());
        let watcher = Watcher::bind(&port)?;
        assert_eq!(status::read(&port)?.wifi_service, Some(WifiState::Starting));
        let mut session = watcher.session()?;
        watcher.live();
        let snapshot = thread::scope(|scope| {
            let request = scope.spawn(|| status::read(&port));
            while !request.is_finished() {
                session.poll(Instant::now(), || status::Snapshot {
                    connected: 1,
                    ..Default::default()
                });
                thread::sleep(Duration::from_millis(1));
            }
            request.join().unwrap()
        })?;
        assert_eq!(snapshot.connected, 1);
        assert!(snapshot.wifi_service.is_none());
        drop(session);
        for state in [
            WifiState::Recovering,
            WifiState::Standby,
            WifiState::Failed {
                reason: "station busy".into(),
                retry: status::Retry::LinkChange,
            },
        ] {
            watcher.publish(state.clone());
            assert_eq!(status::read(&port)?.wifi_service, Some(state));
            assert!(status::Server::bind(&port).is_err());
        }
        drop(watcher);
        assert!(status::Server::bind(&port).is_ok());
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux abstract Unix sockets"]
    fn linux_status_diagnostic_pause_requires_positive_idle_handoff() -> io::Result<()> {
        let port = format!("wifi:pause{}", std::process::id());
        let pid = std::process::id() as i32;
        assert!(request_pause(&port, pid).is_err());
        let watcher = Watcher::bind(&port)?;
        let stop = AtomicBool::new(false);
        // A replaced unit, abandoned connection and an invalid confirmation
        // must all leave the original watcher available.
        assert!(request_pause(&port, pid + 1).is_err());
        assert!(!watcher.pause(&stop, || false));
        let address = SocketAddr::from_abstract_name(address(&port))?;
        let _silent = UnixStream::connect_addr(&address)?;
        assert!(!watcher.pause(&stop, || false));
        let mut invalid = UnixStream::connect_addr(&address)?;
        invalid.write_all(&[0])?;
        assert!(!watcher.pause(&stop, || false));
        assert!(!stop.load(Ordering::Relaxed));
        for busy in [true, false] {
            thread::scope(|scope| -> io::Result<()> {
                let client = scope.spawn(|| request_pause(&port, pid));
                while !client.is_finished() {
                    if watcher.pause(&stop, || busy) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                let result = client.join().unwrap();
                if busy {
                    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ResourceBusy);
                } else {
                    result?;
                }
                assert_eq!(stop.load(Ordering::Relaxed), !busy);
                Ok(())
            })?;
        }
        Ok(())
    }
}
