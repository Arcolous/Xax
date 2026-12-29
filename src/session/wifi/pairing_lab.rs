// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Hardware trial for an already owned pad. Authenticate and save from
//! scratch in a disposable profile, optionally at a new receiver address.
pub(super) mod air;

use super::*;
use std::{
    fs,
    os::fd::{AsRawFd, OwnedFd},
    path::PathBuf,
};

// Match Xax's computer-card prefix. Never borrow the original receiver,
// the card's native identity, or another local profile (even an empty one).
pub(super) fn new_address(state: &Path, native: Mac, saved: Mac) -> io::Result<Mac> {
    for _ in 0..8 {
        let mut bytes = [0; 6];
        openssl::rand::rand_bytes(&mut bytes[3..])?;
        let mac = usb::xbox_address(bytes);
        if mac != saved && mac != native && !state.join(crate::hex(&mac)).try_exists()? {
            return Ok(mac);
        }
    }
    Err(io::Error::other("no unused temporary Xbox address"))
}

// A separate receive queue on the same monitor. No old AP, no beacon,
// no response path. Some radios filter other BSSIDs before the monitor.
// Start after the new-address request to exclude normal power-on probes.
struct Fallback {
    fd: OwnedFd,
    old: Mac,
    peer: Mac,
    observed: bool,
}

impl Fallback {
    fn start(monitor: u32, old: Mac, peer: Mac) -> io::Result<Self> {
        Ok(Self {
            fd: socket::Socket::monitor_fd(monitor, old, MonitorLayout::Reference)?,
            old,
            peer,
            observed: false,
        })
    }

    fn check(&mut self, elapsed: u128) -> io::Result<()> {
        use nix::{
            errno::Errno,
            sys::socket::{MsgFlags, recv},
        };
        if self.observed {
            return Ok(());
        }
        let mut buf = [0; 4096];
        for _ in 0..16 {
            let n = match recv(self.fd.as_raw_fd(), &mut buf, MsgFlags::MSG_TRUNC) {
                Ok(n) if n <= buf.len() => n,
                Ok(_) => continue,
                Err(Errno::EAGAIN | Errno::EINTR) => break,
                Err(e) => return Err(e.into()),
            };
            if let Ok(frame) = frames::parse(&mut buf[..n], self.old, MonitorLayout::Reference)
                && frame.peer == self.peer
                && matches!(frame.kind, Kind::Associate { .. } | Kind::Reassociate)
            {
                self.observed = true;
                println!(
                    "Observed the same pad requesting association at the OLD address by {elapsed} ms. Ignored."
                );
                break;
            }
        }
        Ok(())
    }
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("Cannot release temporary profile {}: {e}", self.0.display());
        }
    }
}

fn paired<T: Air>(s: &Session<Wifi<T>>, original: &Bonds) -> io::Result<bool> {
    use status::PairingFeedback::*;
    match &s.pair.feedback {
        Some(Paired { slot, .. }) => {
            let Some(c) = s.clients.0.get(slot) else {
                return Ok(false);
            };
            if !c.input_ready() || c.retirement().is_some() {
                return Ok(false);
            }
            if s.pair.last_paired != Some(c.mac)
                || s.bonds.credential(c.mac).is_none()
                || s.bonds.credential(c.mac) != original.credential(c.mac)
            {
                return Err(io::Error::other(
                    "paired device did not match the original profile",
                ));
            }
            Ok(true)
        }
        Some(Verifying) | None => Ok(false),
        Some(other) => Err(io::Error::other(other.to_string())),
    }
}

// Observe only the selected pad. In particular, ignore attempts to reconnect
// on power-on before the user holds sync. No session handles these packets.
#[derive(Default)]
struct Silent {
    first: Option<(Mac, Instant)>,
}

impl Silent {
    fn observe(&mut self, frame: Incoming<'_>, now: Instant, saved: &Bonds) -> Option<Duration> {
        saved.credential(frame.peer)?;
        if let Kind::Pair { sequence, .. } = frame.kind {
            let &(peer, start) = &*self.first.get_or_insert((frame.peer, now));
            if frame.peer == peer {
                println!(
                    "Pairing request · sequence {sequence} · {} ms · no reply sent",
                    now.saturating_duration_since(start).as_millis()
                );
            }
        }
        let (peer, start) = self.first?;
        (frame.peer == peer && matches!(frame.kind, Kind::Associate { .. }))
            .then(|| now.saturating_duration_since(start))
    }
}

fn silent_control(
    radio: &Wifi<socket::Socket>,
    saved: &Bonds,
    stop: &AtomicBool,
    guard: &interface::Guard,
) -> io::Result<()> {
    let mut observer = Silent::default();
    let mut buf = [0; 4096];
    radio.io.beacon(true)?;
    println!(
        "READY on channel {}. Silent control. Power on the saved pad and hold sync once until it flashes rapidly.",
        radio.channel()
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let result = (|| loop {
        if stop.load(Ordering::Relaxed) || guard.ended() || Path::new(power::SLEEP).try_exists()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        match observer.first {
            None if Instant::now() >= deadline => {
                return Err(io::Error::other("no saved controller requested pairing"));
            }
            Some((_, start)) if start.elapsed() >= Duration::from_secs(30) => {
                println!("No association observed within 30 seconds of the unanswered request.");
                return Ok(());
            }
            _ => {}
        }
        let Some(n) = radio.io.read(&mut buf, power::POLL)? else {
            continue;
        };
        let Ok(frame) = frames::parse(&mut buf[..n], radio.mac, radio.io.policy().monitor) else {
            continue;
        };
        let waiting = observer.first.is_none();
        if let Some(delay) = observer.observe(frame, Instant::now(), saved) {
            println!(
                "Association request arrived after {} ms without a pairing reply.",
                delay.as_millis()
            );
            return Ok(());
        }
        if waiting && observer.first.is_some() {
            radio.io.beacon(false)?;
        }
    })();
    radio.io.beacon(false)?;
    result
}

#[test]
#[ignore = "requires Linux Unix datagrams"]
fn linux_wifi_fallback_observes_only_the_selected_pad_on_the_old_address() -> io::Result<()> {
    use std::os::unix::net::UnixDatagram;
    let (tx, rx) = UnixDatagram::pair()?;
    rx.set_nonblocking(true)?;
    let old = wire::tests::AP;
    let peer = [2; 6];
    let mut observer = Fallback {
        fd: rx.into(),
        old,
        peer,
        observed: false,
    };
    let frame = |sender, dest, kind| {
        let mut buf = vec![0, 0, 8, 0, 0, 0, 0, 0];
        buf.extend(wire::frame(kind, sender, dest, &[0; 14]));
        buf[24..30].copy_from_slice(&dest);
        buf
    };
    tx.send(&frame([4; 6], old, 0))?;
    tx.send(&frame(peer, [6; 6], 0))?;
    tx.send(&frame(peer, old, 0x40))?;
    observer.check(100)?;
    assert!(!observer.observed);
    tx.send(&frame(peer, old, 0))?;
    observer.check(20_000)?;
    assert!(observer.observed);
    Ok(())
}

#[test]
fn silent_control_requires_a_request_from_the_same_saved_controller() {
    let (one, two, other) = ([2; 6], [4; 6], [6; 6]);
    let saved = Bonds::fixture([one, two]);
    let mut control = Silent::default();
    let at = Instant::now();
    let pair = |peer| Incoming {
        peer,
        signal: None,
        mhz: None,
        kind: Kind::Pair {
            sequence: 1,
            retry: false,
        },
    };
    let assoc = |peer| Incoming {
        peer,
        signal: None,
        mhz: None,
        kind: Kind::Associate { power_on: false },
    };
    assert_eq!(control.observe(pair(other), at, &saved), None);
    assert_eq!(control.observe(assoc(one), at, &saved), None);
    control.observe(pair(one), at, &saved);
    let later = at + Duration::from_secs(20);
    control.observe(pair(one), later, &saved);
    assert_eq!(control.observe(assoc(two), later, &saved), None);
    assert_eq!(
        control.observe(assoc(one), later, &saved),
        Some(Duration::from_secs(20))
    );
}

#[test]
#[ignore = "requires an idle computer card and a physical controller. Use tests/wifi-pair.sh"]
fn isolated_enrollment() -> io::Result<()> {
    let name = std::env::var("XAX_PAIR_WIFI").unwrap_or_default();
    let invalid = || io::Error::other("select a trial mode or a supported channel");
    let variant = std::env::var("XAX_PAIR_MODE").map_err(|_| invalid())?;
    let reference = variant == "--reference";
    let timing = match variant.as_str() {
        "--timing" => Some(air::Trial::Management),
        "--qos" => Some(air::Trial::Qos { long: false }),
        "--qos-long" => Some(air::Trial::Qos { long: true }),
        _ => None,
    };
    let prepared = variant == "--prepared" || variant == "--restore";
    let dual =
        reference || timing.is_some() || matches!(variant.as_str(), "--prepared" | "--observe");
    let adapters = usb::adapters()?;
    let observer = match adapters.as_slice() {
        [adapter]
            if dual
                && matches!(adapter.pid.as_str(), "02e6" | "02fe")
                && std::env::var("XAX_PAIR_PORT").as_deref() == Ok(&adapter.port)
                && fs::read_to_string(adapter.sysfs().join("devnum"))?.trim()
                    == std::env::var("XAX_PAIR_DEVNUM").unwrap_or_default() =>
        {
            Some(adapter)
        }
        [] if !dual => None,
        _ => return Err(io::Error::other("unexpected USB receiver configuration")),
    };
    if !interface::valid_name(&name) || Path::new(power::SLEEP).try_exists()? {
        return Err(io::Error::other(
            "need a Wi-Fi interface and no pending sleep",
        ));
    }
    let silent = variant == "--silent";
    let fresh = timing.is_some()
        || matches!(
            variant.as_str(),
            "--new-address" | "--prepared" | "--observe"
        );
    let mode = match variant.as_str() {
        "--share" | "--monitor-first" | "--silent" | "--new-address" | "--observe"
        | "--reference" | "--prepared" | "--restore" => Mode::Share,
        _ if timing.is_some() => Mode::Share,
        ch => Mode::Dedicated(Some(ch.parse().map_err(|_| invalid())?)),
    };
    interface::computer(&name, mode)?;
    crate::check_inputs()?;
    let stop = crate::stop_signals()?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    let state = Bonds::state_dir()?;
    let _lock = power::try_active_lock(&state, Path::new(power::SLEEP))?
        .ok_or_else(|| io::Error::other("suspend in progress"))?;
    let mut plan = Plan::inspect(&name, mode, false)?;
    let saved = saved::automatic(&state, plan.mac)?;
    let _reservation = control_socket::reserve(saved)?;
    let original = Bonds::open(saved)?;
    if original.paired().is_empty() {
        return Err(io::Error::other(
            "this trial requires a previously paired controller",
        ));
    }
    let mac = if fresh {
        new_address(&state, plan.mac, saved)?
    } else {
        saved
    };
    let _temporary = fresh.then(|| control_socket::reserve(mac)).transpose()?;
    plan.use_saved(mac)?;
    let scratch = Scratch(nix::unistd::mkdtemp("/run/xax-pair-XXXXXX")?);
    let bonds = Bonds::load(&scratch.0, mac)?;
    assert!(bonds.paired().is_empty());
    let port = format!("wifi:{name}");
    let mut status = status::Server::bind(&port)?;
    let mut paused;
    let mut shared = plan.prepare_share(&name)?;
    let channel = plan.scan[0];
    let observer = if let Some(usb) = observer {
        let (usb_name, ifindex) = usb.station()?;
        let mut passive = Plan::inspect(
            &usb_name,
            Mode::Receiver {
                ifindex,
                resume: Some(channel),
            },
            false,
        )?;
        if passive.phy == plan.phy
            || passive.scan[0] != channel
            || (reference && passive.mac != saved)
        {
            return Err(io::Error::other(
                "need independent radios on the same channel and the original receiver for the reference",
            ));
        }
        if let Some(trial) = timing {
            let result = air::timing(plan, passive, &name, &stop, trial);
            if let Some(shared) = shared.as_mut() {
                shared.restore()?;
            }
            println!("Wi-Fi cleanup completed.");
            return result;
        }
        if reference {
            std::mem::swap(&mut plan, &mut passive);
        }
        Some(air::Observer::open(
            passive, channel, mac, saved, &original,
        )?)
    } else {
        None
    };
    let phy = plan.phy;
    let mut support = plan.setup.pairing[pairing::band(channel)];
    if variant == "--monitor-first" {
        if !matches!(
            support,
            pairing::Support::Station | pairing::Support::MonitorRetry
        ) {
            return Err(io::Error::other("6 Mb/s is unavailable on this band"));
        }
        support = pairing::Support::MonitorFirst;
    }
    let io = socket::Socket::bind(plan.start()?, mac)?;
    paused = if matches!(mode, Mode::Dedicated(_))
        && nm::dedicated(&name, interface::Link::Disconnected)? == nm::Action::Pause
    {
        Some(io.interfaces.pause_nm(&name)?)
    } else {
        None
    };
    let channels = io.interfaces.channels.clone();
    let mut radio = Wifi::new(mac, vec![channel], io);
    radio.trial_peers = Some(original.paired().keys().copied().collect());
    radio.shared = mode == Mode::Share && !reference;
    radio.trial_start = observer.as_ref().map(|o| o.start);
    radio.pairing_support = [support; 2];
    let mut session = Session::new(&mut radio, false, Instant::now(), bonds);
    let mut passed = false;
    let role = if observer.is_some() {
        Role::Fixed
    } else {
        Role::Supplement
    };
    let run = |guard: &interface::Guard| {
        if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if silent {
            return silent_control(session.r, &original, &stop, guard);
        }
        let mut fallback = None;
        if fresh {
            session.r.io.interfaces.check()?;
            println!("Verified a new temporary Xbox address. The saved address is not advertised.");
        }
        if prepared {
            if support != pairing::Support::Station || original.paired().len() > 8 {
                return Err(io::Error::other(
                    "need temporary station support and at most eight saved pads",
                ));
            }
            for &peer in original.paired().keys() {
                session.r.stations.add(&session.r.io, peer)?;
            }
            println!(
                "Prepared transmit entries for {} saved addresses. No credentials loaded into the new profile.",
                original.paired().len()
            );
            session.r.pairing_support = [pairing::Support::Prepared; 2];
        }
        let now = Instant::now();
        session.start_pairing(now)?;
        println!("READY on channel {channel} ({support:?}) with an empty temporary profile.");
        if !fresh && !prepared && support == pairing::Support::Station {
            println!(
                "Power on the pad normally now. Wait for 'Prepared' or 5 seconds, then hold sync ONCE until rapid flashing. Leave the sticks at rest."
            );
        } else {
            println!(
                "Turn on one saved pad NOW. Hold its sync button until it flashes rapidly, then move a stick."
            );
        }
        session.listen(&stop, guard, None, &mut status, |s, at| {
            if fresh && let Some(peer) = s.pair.candidate.or(s.pair.last_paired) {
                if fallback.is_none() {
                    fallback = Some(Fallback::start(s.r.io.interfaces.monitor, saved, peer)?);
                }
                if let Some(observer) = &mut fallback {
                    observer.check(s.r.delivery.elapsed_ms(at))?;
                }
            }
            if at >= now + Duration::from_secs(125) {
                return Err(io::Error::other(
                    "no fresh encrypted input before the test deadline",
                ));
            }
            passed = paired(s, &original)?;
            if passed {
                println!(
                    "Encrypted input observed {} ms after first submission.",
                    s.r.delivery.elapsed_ms(at)
                );
            }
            Ok(passed)
        })
    };
    let trial = || channels.guard(role, None, &mut shared, run);
    let result = match observer {
        Some(observer) => observer.record(trial),
        None => trial(),
    };
    let peer = session.pair.last_paired;
    let enrollment = (|| {
        if Bonds::open(saved)?.paired() != original.paired()
            || (fresh && state.join(crate::hex(&mac)).try_exists()?)
        {
            return Err(io::Error::other(
                "unexpected change to the normal Xax profiles",
            ));
        }
        println!("Original Xax pairings unchanged.");
        result?;
        if silent {
            if !session.bonds.paired().is_empty() {
                return Err(io::Error::other("unexpected profile change during control"));
            }
            println!("Silent control complete. No pairing replies sent. Saved records unchanged.");
            return Ok(());
        }
        let peer = peer
            .filter(|_| passed)
            .ok_or_else(|| io::Error::other("test interrupted"))?;
        let reloaded = Bonds::load(&scratch.0, mac)?;
        if reloaded.paired().len() != 1 || reloaded.credential(peer) != original.credential(peer) {
            return Err(io::Error::other("profile verification failed"));
        }
        if fresh {
            session.r.io.interfaces.check()?;
            println!(
                "PASS. Verified enrollment and encrypted input from the saved pad at the NEW receiver address."
            );
        } else {
            println!("PASS. Empty-profile enrollment and encrypted input verified.");
            println!(
                "The pad already knew this radio address. A saved reconnect can also lead to association."
            );
        }
        Ok(())
    })();
    if let Err(error) = &enrollment {
        eprintln!("Enrollment failed: {error}");
    }
    if session.pair.opened_at.is_some() || session.pair.candidate.is_some() {
        session.end_pairing(status::PairingFeedback::Cancelled)?;
    }
    drop(session);
    drop(radio);
    let removed = roam::wait_for_removal(phy);
    let shared = shared.as_mut().map(|c| c.restore()).transpose();
    let paused = paused.as_mut().map(|p| p.restore()).transpose();
    removed
        .and(shared)
        .and(paused)
        .map_err(|e| io::Error::new(e.kind(), format!("Wi-Fi cleanup failed: {e}")))?;
    println!("Wi-Fi cleanup completed.");
    enrollment
}
