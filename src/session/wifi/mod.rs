//! One Linux Wi-Fi transport for an Xbox receiver or a user-selected radio.
//! The session still authorizes every association and authenticates
//! the controller before accepting protected GIP or creating Linux devices.
mod ccmp;
mod feedback;
mod frames;
mod interface;
mod netlink;
mod nm;
mod pairing;
#[cfg(test)]
mod pairing_lab;
mod passive;
pub(super) mod polling;
mod roam;
mod saved;
mod socket;
#[cfg(test)]
mod tests;
mod timing;
mod toggle;
mod wake;

use super::{Bonds, Event, Mac, RetryBeacon, Session, Wireless, control_socket, wire};
use crate::{gip::SYSTEM, power, status, usb};
use frames::{Incoming, Kind, Rejection, Reply};
pub(crate) use interface::receiver_wake;
use interface::{Mode, Plan};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};
pub(crate) use toggle::{Preference, Settings, automatic_port, settings};

const HELP: &str = "Optional computer Wi-Fi for Xbox Wireless
Usage: xax wifi [status]
       xax wifi on [INTERFACE]
       xax wifi off
       xax wifi mode [shared | dedicated]
       xax wifi probe INTERFACE [--share | --dedicated [--channel N]]
       xax wifi report INTERFACE
       xax wifi test-radio INTERFACE [--share | --dedicated [--channel N]]
       xax wifi test-wake INTERFACE [--share | --dedicated [--channel N] [--pause-nm]]
       xax wifi run INTERFACE --auto [--share | --dedicated] [--wake]
       xax wifi run INTERFACE [--share | --dedicated [--channel N] [--pause-nm]]
                              [--pair | --saved] [--wifi-only] [--wake]

Automatic switching
  Run xax wifi for setup instructions or xax wifi status for a quick check.
  sudo xax wifi on enables the service across reboots. Dongles take priority.
  Shared mode is the default. An unblocked card works independently when
  disconnected and shares Wi-Fi when connected. Auto-connect stays enabled.
  Save a different mode with sudo xax wifi mode dedicated. The service waits
  for a disconnected card in dedicated mode. Disable with sudo xax wifi off.
  If reception stalls, Xax stops and leaves the station to the network manager.
  Check Wi-Fi before retrying with sudo xax wifi on.
  Games keep their gamepads for up to 60 seconds during Wi-Fi transitions
  and 30 seconds during receiver switches.
  Use xax pair --wait, xax paired and xax unpair SLOT without a dongle.
  Changes apply to the selected profile, including when the adapter returns.

Manual sessions
  probe        Check the card’s capabilities without changing its settings
  report       Print a shareable JSON capability report without scanning
  test-radio   Briefly start the radio with pairing closed
  test-wake    Test one manual suspend and reconnect with a paired controller
               Uses the automatic profile read-only. Stop the card service first.
  run          Use the selected card until you press Ctrl-C

  --wake       Try experimental controller wake with an AP and saved controllers
               Requires the Xax systemd sleep hook. Other traffic can wake the PC.
               No Wi-Fi Direct or temporary 6 GHz roam. Off by default.

  --auto       Run the automatic service in the foreground using the saved mode
  --wifi-only  Keep using the card even when a dongle is plugged in
  --saved      Use one saved adapter profile read-only
  --pair       Open pairing once using the card’s own profile
  --dedicated  Reserve a disconnected card. With --auto or --saved and dongle
               priority, NetworkManager 1.58+ pauses scans and auto-connect.
  --channel N  Lock the card to one channel (implies --dedicated)
  --pause-nm   Require paused scans (implies --dedicated, requires NM 1.58+)
  --share      Use the card independently until Wi-Fi connects, then share
               the active connection. On 6 GHz, run and test-radio
               request a temporary roam to 5 GHz on the same network using
               NetworkManager and wpa_supplicant. Xax holds the selected AP
               during sharing and pauses station power saving where supported.
               Probe only reads the cache.

  Disconnected cards scan permitted Xbox channels for pairing and reconnects.
  After repeated link problems, Xax can try a better channel once everyone
  disconnects. While connected, Xax measures quality on the network’s channel.
  It uses history only when a 6 GHz connection already needs a 5 GHz move.
  Use xax status SLOT to see channel changes or passive measurements.
  Only one radio can use a saved profile at a time. Check connected devices
  with xax status --port wifi:INTERFACE. Sharing can disrupt Wi-Fi even after
  Xax exits. Keep another connection available when sharing.";

// Unlike a rejected channel or a connection change, a confirmed receive
// stall can persist after the Xbox interfaces are gone. Never restart into it.
#[derive(Debug)]
struct ReceptionStalled;

impl std::fmt::Display for ReceptionStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shared Wi-Fi stopped receiving. Xax stopped using the card. Check Wi-Fi connectivity before retrying")
    }
}

impl std::error::Error for ReceptionStalled {}

pub(crate) fn reception_stalled(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<ReceptionStalled>())
}

// An expected change of station state starts a new plan. It must never
// suppress the new connection as a failed attempt to share it.
#[derive(Debug)]
struct StationChanged;

impl std::fmt::Display for StationChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Wi-Fi connection changed. Rechecking the station")
    }
}

impl std::error::Error for StationChanged {}

fn station_changed() -> io::Error {
    io::Error::other(StationChanged)
}

fn is_station_change(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<StationChanged>())
}

pub(crate) fn port(value: &str) -> bool {
    value
        .strip_prefix("wifi:")
        .is_some_and(interface::valid_name)
}

fn card_mode(request: Option<Preference>, channel: Option<u8>, pause: bool) -> Option<Mode> {
    match (request, channel, pause) {
        (None | Some(Preference::Shared), None, false) => Some(Mode::Share),
        (Some(Preference::Shared), ..) => None,
        _ => Some(Mode::Dedicated(channel)),
    }
}

pub(crate) fn command(args: &[String]) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, HELP);
    match args {
        [] => return toggle::overview(),
        [cmd] if cmd == "status" => return toggle::status(),
        [cmd] if cmd == "off" => return toggle::off(),
        [cmd] if cmd == "mode" => {
            println!("{}", toggle::preference()?.name());
            return Ok(());
        }
        [cmd, mode] if cmd == "mode" => {
            return toggle::set_mode(match mode.as_str() {
                "shared" => Preference::Shared,
                "dedicated" => Preference::Dedicated,
                _ => return Err(invalid()),
            });
        }
        [cmd] if cmd == "on" => return toggle::on(None),
        [cmd, name] if cmd == "on" && interface::valid_name(name) => return toggle::on(Some(name)),
        [cmd, name] if cmd == "report" && interface::valid_name(name) => {
            return interface::report(name);
        }
        [cmd, name] if cmd == "restore" && interface::valid_name(name) => {
            return nm::restore_service(name);
        }
        _ => {}
    }
    if let [flag] = args
        && matches!(flag.as_str(), "--help" | "-h")
    {
        println!("{HELP}");
        return Ok(());
    }
    let [action, name, flags @ ..] = args else {
        return Err(invalid());
    };
    if !matches!(
        action.as_str(),
        "run" | "probe" | "test-radio" | "test-wake"
    ) || !interface::valid_name(name)
    {
        return Err(invalid());
    }
    let testing = action == "test-wake";
    let mut wake = testing;
    let mut start = if testing {
        Start::TestWake
    } else {
        Start::Normal
    };
    let (mut pause, mut fixed, mut request, mut channel) = (false, false, None, None);
    let mut flags = flags.iter();
    let running = action == "run";
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--auto" if running && start == Start::Normal => start = Start::Automatic,
            "--wake" if running && !wake => wake = true,
            "--wifi-only" if running && !fixed => fixed = true,
            "--pause-nm" if (running || testing) && !pause => pause = true,
            "--pair" if running && start == Start::Normal => start = Start::Pair,
            "--saved" if running && start == Start::Normal => start = Start::Saved,
            "--share" if request.is_none() => request = Some(Preference::Shared),
            "--dedicated" if request.is_none() => request = Some(Preference::Dedicated),
            "--channel" if channel.is_none() => {
                let ch = flags
                    .next()
                    .ok_or_else(invalid)?
                    .parse()
                    .map_err(|_| invalid())?;
                channel = Some(ch);
            }
            _ => return Err(invalid()),
        }
    }
    let automatic = start == Start::Automatic;
    if automatic && (channel.is_some() || fixed || pause) {
        return Err(invalid());
    }
    if automatic && request.is_none() {
        request = Some(toggle::preference()?);
    }
    let mode = card_mode(request, channel, pause).ok_or_else(invalid)?;
    if action == "probe" {
        return interface::probe(name, mode);
    }
    if mode == Mode::Share {
        eprintln!(
            "Sharing can interrupt Wi-Fi even after Xax exits. Keep another connection available."
        );
    }
    let stop = crate::stop_signals()?;
    let supplement =
        automatic || (!fixed && !pause && start == Start::Saved && mode != Mode::Share);
    if wake {
        eprintln!(
            "Experimental Wi-Fi wake. Unrelated traffic may wake the PC. Use the installed Xax sleep hook and keep a manual wake method available."
        );
    }
    if wake || pause || supplement || mode == Mode::Share {
        signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    }
    if testing {
        return wake::test(name, mode, pause, &stop);
    }
    if !running {
        let mode = if mode == Mode::Share {
            let station = Path::new("/sys/class/net").join(name);
            nm::Sharing::default()
                .next(&station, name)?
                .ok_or_else(|| io::Error::other("Wi-Fi is blocked or changing state"))?
        } else {
            mode
        };
        let mut plan = Plan::inspect(name, mode, false)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let shared = plan.prepare_share(name)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mac = plan.mac;
        let phy = plan.phy;
        let io = socket::Socket::bind(plan.start()?, mac)?;
        io.beacon(false)?;
        for _ in 0..10 {
            std::thread::sleep(power::POLL);
            io.interfaces.channels.check_watch()?;
        }
        io.interfaces.check()?;
        drop(io);
        if let Some(mut shared) = shared {
            shared.restore()?;
        } else {
            roam::wait_for_removal(phy)?;
        }
        println!("Radio test passed. Controller connections were not tested.");
        return Ok(());
    }
    interface::computer(name, mode)?;
    crate::check_inputs()?;
    let port = format!("wifi:{name}");
    let station = Path::new("/sys/class/net").join(name);
    let mut waiting = false;
    let mut sharing = nm::Sharing::default();
    let mut card = || {
        if Path::new(power::SLEEP).is_dir() {
            return Ok(());
        }
        let (session_mode, pause) = if mode == Mode::Share {
            let selected = match sharing.next(&station, name) {
                Err(e) if automatic => {
                    if !waiting {
                        eprintln!("Cannot check Wi-Fi on {name}: {e}");
                    }
                    None
                }
                result => result?,
            };
            (selected, false)
        } else if supplement {
            match nm::dedicated(name, interface::link(&station)?)? {
                nm::Action::Wait => (None, false),
                nm::Action::Pause => (Some(mode), true),
                nm::Action::Leave => (Some(mode), false),
            }
        } else {
            if pause {
                nm::require_reset()?;
            }
            (Some(mode), pause)
        };
        let Some(session_mode) = session_mode else {
            if !waiting {
                let condition = if mode == Mode::Share {
                    "Wi-Fi to be unblocked and settle"
                } else {
                    "a disconnected, unblocked radio"
                };
                println!("Waiting for {condition} on {name}.");
                waiting = true;
            }
            return Ok(());
        };
        waiting = false;
        let role = if fixed { Role::Fixed } else { Role::Supplement };
        let plan = if wake {
            Plan::with_wake(name, session_mode, automatic)
        } else {
            Plan::inspect(name, session_mode, false)
        };
        match plan.and_then(|plan| run(plan, name, &port, start, pause, &stop, role)) {
            // Handle a confirmed stall before a concurrent carrier change
            // can hide it. Exit without a systemd restart or a second roam.
            Err(e) if reception_stalled(&e) => return Err(e),
            Err(e) if mode == Mode::Share && is_station_change(&e) => {
                println!("{e}.");
            }
            // A dongle can arrive after the last scan and reserve this
            // profile during card setup. Yield without killing the watcher.
            Err(e)
                if !fixed
                    && e.kind() == io::ErrorKind::AddrInUse
                    && crate::watch::dongle_present(&usb::adapters()?) =>
            {
                return Ok(());
            }
            Err(e) if mode == Mode::Share => {
                let attempted = if session_mode == Mode::Independent {
                    interface::Link::Disconnected
                } else {
                    interface::Link::Connected
                };
                if !interface::link(&station).is_ok_and(|now| now != attempted) {
                    if !automatic {
                        return Err(e);
                    }
                    eprintln!(
                        "Cannot use {name}: {e}. Waiting for a Wi-Fi link change. To retry, turn Xax Wi-Fi off and on."
                    );
                    sharing.failed(&station, attempted);
                    return Ok(());
                }
            }
            // A station can start connecting during dedicated setup.
            Err(e) if supplement => {
                let link = interface::link(&station)?;
                let expected = if pause {
                    nm::Action::Pause
                } else {
                    nm::Action::Leave
                };
                if link != interface::Link::Disconnected
                    || (e.kind() == io::ErrorKind::ResourceBusy
                        && nm::dedicated(name, link)? != expected)
                {
                    return Ok(());
                }
                return Err(e);
            }
            Ok(_) => {}
            Err(e) => return Err(e),
        }
        // A later handoff must not reopen a pairing invitation.
        if start == Start::Pair {
            start = Start::Normal;
        }
        Ok::<_, io::Error>(())
    };
    // Systemd already starts one service per dongle, including models
    // explicitly configured for direct USB. Without the installation the
    // foreground watcher serves the dongle itself using the stock driver.
    let target = if fixed {
        crate::watch::Target::Card(&mut card)
    } else {
        let managed = Path::new("/run/systemd/system").is_dir()
            && [
                "/usr/local/lib/systemd/system/xax@.service",
                "/etc/systemd/system/xax@.service",
            ]
            .iter()
            .any(|p| Path::new(p).is_file());
        crate::watch::Target::Supplement {
            name,
            managed,
            card: &mut card,
        }
    };
    crate::watch::run(target, &stop, |adapter| {
        crate::serve(
            adapter,
            &crate::Backend::Wifi { native_wake: true },
            false,
            &stop,
        )
    })
}

enum Role<'a> {
    Receiver(
        Option<usb::ReceiverControls>,
        Option<(&'a usb::Adapter, &'a std::fs::File)>,
    ),
    Supplement,
    Fixed,
}

#[derive(Clone, Copy, PartialEq)]
enum Start {
    Normal,
    Automatic,
    Pair,
    Saved,
    Triggers,
    TestWake,
}

impl Start {
    fn read_only(self) -> bool {
        matches!(self, Self::Saved | Self::TestWake)
    }
}

pub(crate) fn receiver(
    adapter: &crate::usb::Adapter,
    test_triggers: bool,
    stop: &AtomicBool,
    resume: Option<u8>,
    wake: Option<&std::fs::File>,
) -> io::Result<Option<u8>> {
    // A saved radio block is not a service failure. Stay on this USB
    // device until the user releases it, without touching any switch.
    let mut blocked = false;
    let (name, ifindex) = loop {
        match adapter.station() {
            Err(e) if e.kind() == io::ErrorKind::NetworkDown => {
                if !blocked {
                    eprintln!("{e}");
                    blocked = true;
                }
                if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).is_dir() {
                    return Ok(resume);
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            result => break result?,
        }
    };
    let plan = Plan::inspect(&name, Mode::Receiver { ifindex, resume }, false)?;
    let start = if test_triggers {
        Start::Triggers
    } else {
        Start::Normal
    };
    let controls = usb::ReceiverControls::open(adapter)?;
    run(
        plan,
        &name,
        &adapter.port,
        start,
        false,
        stop,
        Role::Receiver(controls, wake.map(|active| (adapter, active))),
    )
}

// Closing the owner socket only schedules removal. SharedConnection
// already waits when it has station settings to restore.
struct InterfaceCleanup {
    phy: u32,
    wait: bool,
}

impl Drop for InterfaceCleanup {
    fn drop(&mut self) {
        if (self.wait || Path::new(power::SLEEP).is_dir())
            && let Err(e) = roam::wait_for_removal(self.phy)
        {
            eprintln!("Wi-Fi interface cleanup: {e}");
        }
    }
}

fn run(
    mut plan: Plan,
    name: &str,
    port: &str,
    start: Start,
    pause: bool,
    stop: &AtomicBool,
    role: Role<'_>,
) -> io::Result<Option<u8>> {
    // Explicit --saved borrows an identity read-only. Automatic mode
    // owns the selected profile under the same reservation as a receiver.
    let native = plan.mac;
    match start {
        Start::Saved => plan.use_saved(saved::select(&Bonds::state_dir()?, native)?)?,
        Start::Automatic | Start::TestWake => {
            plan.use_saved(saved::automatic(&Bonds::state_dir()?, native)?)?
        }
        _ => {}
    }
    // Drop the AP, monitor and identity before a potentially slow station
    // restore. A dongle can take over without waiting on NetworkManager.
    // Declared first so sleep waits for both interface removal and
    // restoration of the shared or paused station, including on errors.
    let mut active = None;
    let mut paused;
    let mut shared;
    let mut cleanup;
    let _reservation = control_socket::reserve(plan.mac)?;
    if matches!(role, Role::Supplement) && crate::watch::dongle_present(&usb::adapters()?) {
        return Ok(None);
    }
    // The outgoing driver could have renamed or unpaired a controller
    // while we were waiting for its radio reservation.
    let bonds = Bonds::open(plan.mac)?;
    if !matches!(role, Role::Receiver(..)) {
        // A card plan depends on the current network and must be discarded
        // if suspend races setup. USB receivers already hold a per-port lock.
        let Some(lock) = power::try_active_lock(&Bonds::state_dir()?, Path::new(power::SLEEP))?
        else {
            return Ok(None);
        };
        active = Some(lock);
    }
    if start.read_only() && bonds.paired().is_empty() {
        return Err(io::Error::other(
            "the saved adapter profile has no paired controllers",
        ));
    }
    let mac = plan.mac;
    let (saved, reconnect) =
        saved::Channel::prepare(plan.mode, start, &mut plan.scan, &bonds, native, mac);
    let saved = match plan.mode {
        Mode::Share if !start.read_only() => Some(saved::Channel::load(&bonds, native)),
        _ => saved,
    }
    .map(|channel| saved::Writer {
        channel,
        radio: native,
        history: plan.history.take(),
    });
    let mut status = status::Server::bind(port)?;
    let channel = plan.scan[0];
    let scan = plan.scan.clone();
    let shared_radio = plan.mode == Mode::Share;
    let shared_mode = plan.mode.is_shared();
    let cancelled = || stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).is_dir();
    if cancelled() {
        return Ok(None);
    }
    shared = plan.prepare_share(name)?;
    if cancelled() {
        return Ok(None);
    }
    let pairing_support = plan.pairing_support;
    let trigger = plan.wake;
    let phy = plan.phy;
    cleanup = (shared.is_none() && !matches!(role, Role::Receiver(..))).then(|| InterfaceCleanup {
        phy,
        wait: shared_mode,
    });
    let io = socket::Socket::bind(plan.start()?, mac)?;
    paused = pause.then(|| io.interfaces.pause_nm(name)).transpose()?;
    // The status socket already reserves this port. Only accept commands
    // once the session can process them without waiting for a roam.
    let mut control = control_socket::Server::new(control_socket::adapter(port)?)?;
    let channels = io.interfaces.channels.clone();
    let mut radio = Wifi::new(mac, scan, io);
    if radio.io.generic_card() && std::env::var("XAX_WIFI_TIMING").as_deref() == Ok("1") {
        radio.io.enable_timing(mac);
    }
    radio.shared = shared_radio;
    radio.pairing_support = pairing_support;
    if let Role::Receiver(Some(controls), _) = &role {
        radio.indicator = Some(controls.indicator());
    }
    let now = Instant::now();
    let mut session = Session::new(&mut radio, start == Start::Triggers, now, bonds);
    let mut trial = (start == Start::TestWake).then(|| wake::Trial::new(now));
    session.read_only = start.read_only();
    if shared_radio && trial.is_none() {
        session.passive = Some(super::channels::Passive::default());
    }
    if session.r.scan.len() == 1 || (reconnect.is_none() && !matches!(role, Role::Receiver(..))) {
        // A new card with no saved controllers waits for explicit pairing.
        session.pair.close();
    } else if let Some(first) = reconnect {
        session.pair.reconnect_scan(now, first);
    }
    println!(
        "Xbox Wireless over Linux Wi-Fi on {port} ({name}), channel {channel} · {} paired device(s)",
        session.bonds.paired().len()
    );
    if start == Start::Pair {
        session.start_pairing(Instant::now())?;
        println!("Hold the pairing button on one controller until the Xbox light flashes rapidly.");
    } else if start == Start::TestWake {
        println!("Turn on exactly one paired controller and move a stick within 90 seconds.");
    } else if start == Start::Saved {
        println!("Turn on a paired controller.");
    } else {
        println!("Pair with xax pair --wait --port {port}");
    }
    let wake = match &role {
        Role::Receiver(_, wake) => *wake,
        _ => None,
    };
    if trial.is_none() {
        session.resume_gamepads(mac);
    }
    let supplement = matches!(role, Role::Supplement);
    let result =
        channels.guard(role, saved, &mut shared, |guard| {
            let result = session.listen(stop, guard, Some(&mut control), &mut status, |s, now| {
                match &mut trial {
                    Some(test) => test.observe(s, now),
                    None => Ok(false),
                }
            });
            // The last report can arrive just before shutdown or a handoff.
            session.confirm_channel(guard);
            result
        });
    session.r.io.report_timing();
    if shared_mode {
        // The station guard owns the wait if it has settings to restore.
        cleanup
            .get_or_insert_with(|| InterfaceCleanup { phy, wait: false })
            .wait = shared.is_none();
    }
    if let Some(peer) = session.pair.waiter.take() {
        control_socket::reply(
            peer,
            Err(io::Error::other("Wi-Fi session ended during pairing")),
        );
    }
    // Only a completed sleep preparation with an authenticated controller
    // can override the saved channel on resume.
    let sleeping = session.r.stopping;
    let resume = (sleeping && session.clients.0.values().any(|c| c.connected()))
        .then(|| session.r.channel());
    if !sleeping {
        // A normal exit or handoff must not power down the controller.
        session.r.stopping = true;
        for (&id, client) in &mut session.clients.0 {
            client.stop_outputs(id, session.r);
        }
    }
    if trial.is_none() {
        let transition = shared_mode
            && !sleeping
            && !stop.load(Ordering::Relaxed)
            && result.as_ref().is_err_and(is_station_change);
        session.park_gamepads(
            mac,
            if transition {
                super::gamepads::WIFI_HANDOFF
            } else {
                super::gamepads::GRACE
            },
        );
    }
    if let Some(trigger) = trigger {
        result?;
        if !sleeping || stop.load(Ordering::Relaxed) || session.bonds.paired().is_empty() {
            return Ok(None);
        }
        // Close clients, their session keys and the packet socket. Retain
        // only the interface owner and profile reservation across sleep.
        if let Err(e) = session.wake_ready() {
            if trial.is_some() {
                return Err(e);
            }
            eprintln!("Skipping Wi-Fi wake on {port}: {e}");
            return Ok(None);
        }
        if let Some(test) = &trial {
            test.ready(&session)?;
        }
        drop(session);
        drop(control);
        drop(status);
        let interfaces = radio.into_interfaces();
        let attempt = (|| {
            if let Some(connection) = &mut shared {
                connection.prepare_wake()?;
            }
            cleanup
                .get_or_insert_with(|| InterfaceCleanup { phy, wait: false })
                .wait = true;
            interfaces.sleep(trigger, &mut active, stop, supplement, trial.is_some())
        })();
        if let Some(test) = trial {
            attempt?;
            active = power::try_active_lock(&Bonds::state_dir()?, Path::new(power::SLEEP))?;
            if active.is_none() || stop.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            test.reconnect(interfaces, mac, channel, shared_radio, port, stop)?;
            // The trial reports success only after teardown. Shared station
            // overrides were released by prepare_wake before arming.
            if let Some(guard) = &mut cleanup {
                guard.wait = false;
            }
            roam::wait_for_removal(phy)?;
            if let Some(guard) = &mut paused {
                guard.restore()?;
            }
            return Ok(Some(channel));
        }
        if let Err(e) = attempt {
            eprintln!("Wi-Fi wake on {port} failed: {e}");
        }
        // The watcher rediscovers the card and starts a fresh session.
        return Ok(None);
    }
    if sleeping
        && let Some((adapter, active)) = wake
        && result.is_ok()
        && !stop.load(Ordering::Relaxed)
        && !session.bonds.paired().is_empty()
        && Path::new(power::SLEEP).is_dir()
    {
        // The interface guard has joined and released the LED/button USB
        // handle. Retire client secrets, accessories and control sockets
        // while retaining the verified AP and the exclusive radio identity.
        let peers: Vec<_> = session.bonds.paired().keys().copied().collect();
        let channel = session.r.channel();
        drop(session);
        drop(control);
        drop(status);
        let prepared = radio.io.interfaces.check().and_then(|()| {
            crate::radio::handoff::sleep(adapter, active, stop, mac, channel, &peers)
        });
        match prepared {
            Ok(()) => return Ok(Some(channel)),
            Err(e) => eprintln!("Native wake on {port} failed: {e}"),
        }
    }
    result.map(|()| resume)
}

// The hardware boundary also permits deterministic controller tests with
// no network devices, permissions or radio transmissions.
trait Air {
    fn generic_card(&self) -> bool;
    fn rejected(&self, reason: Rejection);
    fn beacon(&self, pairing: bool) -> io::Result<()>;
    fn tune(&self, channel: u8, pairing: bool) -> io::Result<()>;
    fn retry_pairing(&self, frame: &[u8]) -> io::Result<()>;
    fn pairing_station(&self, peer: Mac, add: bool) -> io::Result<()>;
    fn management(&self, frame: &[u8]) -> io::Result<u64>;
    fn transmit(&self, frame: &[u8], setup: bool) -> io::Result<()>;
}

fn tx_rejected(error: &io::Error) -> bool {
    use nix::libc::{EBUSY, ENOBUFS};
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    ) || matches!(error.raw_os_error(), Some(EBUSY | ENOBUFS))
}

struct Peer {
    mac: Mac,
    last_seen: Instant,
    sequence: Cell<u16>,
    polls: u32,
    last_poll: Option<(u8, u16)>,
    last_setup_seq: [Option<u16>; 16],
    start_sent: bool,
    encryption_reply: Cell<EncryptionReply>,
    setup: bool,
    next_empty: Option<Instant>,
    skip_empty: bool,
    null: [u8; 26],
    pending: RefCell<VecDeque<Command>>,
    stalled: Cell<bool>,
    key: Option<ccmp::Key>,
}

#[derive(Clone, Copy, PartialEq)]
enum EncryptionReply {
    Unsent,
    AwaitingAck(u64),
    Closed,
}

struct Command {
    frame: Vec<u8>,
    kind: CommandKind,
}

// Retire obsolete work without inspecting or reordering queued frames.
#[derive(PartialEq)]
enum CommandKind {
    Discovery,
    IdentifyRetry(u8),
    Rumble {
        endpoint: u8,
        expires: Option<Instant>,
    },
    SetupAck {
        command: u8,
        sequence: u8,
        partial: bool,
    },
    Other,
}

impl Command {
    // A queued Identify retry marks an unfinished discovery round. Never
    // discard a standalone Start or other output after discovery.
    fn retire_discovery(pending: &mut VecDeque<Self>) {
        if pending
            .iter()
            .any(|c| matches!(c.kind, CommandKind::IdentifyRetry(_)))
        {
            pending.retain(|c| {
                !matches!(
                    c.kind,
                    CommandKind::Discovery | CommandKind::IdentifyRetry(_)
                )
            });
        }
    }

    fn security_fragment(&self) -> Option<&[u8]> {
        let data = self.frame.get(26..)?;
        // Include the zero-length terminator of a fragmented host key.
        // Security Complete is a separate, non-reliable command (0x20).
        (self.frame[1] & 0x40 == 0 && matches!(data, [6, 0x30 | 0xf0 | 0xb0 | 0xa0, _, _, ..]))
            .then_some(data)
    }
}

// A controller in power-save mode opens one receive window per uplink.
// Keep only outbound commands here. Inbound input never waits for a poll.
const MAX_PENDING: usize = 16;
// Use the voice access category for short controller commands. On the
// MT7922 the controller answered Identify at TID 6 after TID 0 timed out.
// Set the traffic ID before sealing, as it is part of the CCMP nonce and AAD.
const COMMAND_TID: u8 = 6;
// Empty replies compete with other pads' uplinks. Their pacing is
// independent of setup TX rates, command delivery and hardware ACKs.
const EMPTY_INTERVAL: Duration = Duration::from_millis(62);

impl Peer {
    fn new(ap: Mac, peer: Mac) -> Self {
        let mut null = wire::frame(0x02c8, ap, peer, &[0, 0]);
        null[2] = 100;
        Self {
            mac: peer,
            last_seen: Instant::now(),
            sequence: Cell::new(0),
            polls: 0,
            last_poll: None,
            last_setup_seq: [None; 16],
            start_sent: false,
            encryption_reply: Cell::new(EncryptionReply::Unsent),
            setup: true,
            next_empty: None,
            skip_empty: false,
            null: null.try_into().unwrap(),
            pending: RefCell::new(VecDeque::with_capacity(MAX_PENDING)),
            stalled: Cell::new(false),
            key: None,
        }
    }

    // Summarize evidence already collected during setup. A successful
    // submission alone cannot establish that the controller heard us.
    fn setup_stage(&self) -> &'static str {
        if self.key.is_some() {
            "installed link key"
        } else if self.start_sent {
            "submitted START"
        } else if self.last_setup_seq.iter().any(Option::is_some) {
            "received setup data"
        } else if self.polls != 0 {
            "received QoS polls without setup data"
        } else {
            "submitted association reply without receiving polls or setup data"
        }
    }

    fn encode(&self, ap: Mac, secure: bool, data: &[u8]) -> io::Result<Vec<u8>> {
        // Reserve the whole command once, including the CCMP header and tag.
        let mut frame = Vec::with_capacity(26 + data.len() + if secure { 16 } else { 0 });
        frame.extend(wire::header(
            if secure { 0x4288 } else { 0x0288 },
            ap,
            self.mac,
        ));
        frame[2] = 160;
        frame.extend([COMMAND_TID, 0]);
        if secure {
            let key = self
                .key
                .as_ref()
                .ok_or_else(|| io::Error::other("missing Wi-Fi link key"))?;
            let header = *frame.first_chunk().unwrap();
            key.seal(&header, data, &mut frame)?;
        } else {
            frame.extend(data);
        }
        Ok(frame)
    }

    // A single wake can carry several GIP messages. Let reassembly produce
    // the cumulative ACK before choosing a response, including for fragments
    // that implicitly need an ACK at the start or end of a transfer.
    fn setup_window(&mut self, mut data: &[u8]) -> bool {
        let pending = self.pending.get_mut();
        let mut defer = false;
        while let Some((frame, rest)) = crate::gip::Frame::decode(data) {
            data = rest;
            if !frame.valid_flags() || frame.endpoint() != 0 || frame.flags & SYSTEM == 0 {
                continue;
            }
            if frame.command == 4 && frame.starts_message() && !frame.payload.is_empty() {
                Command::retire_discovery(pending);
            }
            if (frame.command == 4 || (frame.command == 6 && self.key.is_none()))
                && frame.may_need_ack()
                && pending
                    .front()
                    .is_none_or(|c| matches!(c.kind, CommandKind::SetupAck { .. }))
            {
                defer = true;
            }
            // Either the transport ACK or the actual security response can
            // supersede a queued retry before it takes this wake window.
            if self.key.is_none() {
                let transport_ack = frame.command == 1
                    && frame.flags == SYSTEM
                    && matches!(frame.payload, [0, 6, ..] if frame.payload.len() == 9);
                if transport_ack && pending.is_empty()
                    || (transport_ack || frame.command == 6)
                        && pending.iter().any(|c| c.security_fragment().is_some())
                {
                    defer = true;
                }
            }
        }
        defer
    }

    // A delayed completion for another request must not cancel the next
    // command. Only plain Identify has a recognizable TX status here.
    fn acknowledge_identify(&mut self, sequence: u16, request: u8) {
        if self.sequence.get() == sequence.wrapping_add(0x10) {
            self.pending.get_mut().pop_front_if(|cmd| {
                cmd.kind == CommandKind::IdentifyRetry(request) && cmd.frame[1] & 0x40 == 0
            });
        }
    }

    // Empty replies and data use a single sequence space on the Xbox
    // adapter. Assign at delivery, after the queue order is known. CCMP
    // masks these twelve sequence bits out of the authenticated header.
    fn transmit(&self, io: &impl Air, frame: &mut [u8]) -> io::Result<()> {
        let seq = self.sequence.get();
        frame[22..24].copy_from_slice(&seq.to_le_bytes());
        io.transmit(frame, self.setup)?;
        self.sequence.set(seq.wrapping_add(0x10));
        Ok(())
    }

    fn respond(&mut self, io: &impl Air, now: Instant) -> io::Result<()> {
        self.last_seen = now;
        let pending = self.pending.get_mut();
        // Short hardware-timed effects may have no explicit stop. Do not
        // start them after their entire playback interval has elapsed.
        while pending
            .pop_front_if(|command| {
                matches!(command.kind,
            CommandKind::Rumble { expires: Some(end), .. } if now >= end)
            })
            .is_some()
        {}
        let mut command = pending.pop_front();
        if command.is_none() && (self.skip_empty || self.next_empty.is_some_and(|due| now < due)) {
            return Ok(());
        }
        let mut null = self.null;
        let frame = match &mut command {
            Some(cmd) => cmd.frame.as_mut_slice(),
            None => &mut null,
        };
        match self.transmit(io, frame) {
            Ok(()) => {
                if frame[0] == 0xc8 && self.next_empty.is_some() {
                    self.next_empty = Some(now + EMPTY_INTERVAL);
                }
                if self.key.is_none()
                    && frame
                        .get(26..)
                        .is_some_and(|body| matches!(body, [5, SYSTEM, _, 1, 0]))
                {
                    self.start_sent = true;
                }
                Ok(())
            }
            // Only a post-setup empty reply is optional. An explicit
            // refusal applies to this association, never to queued commands.
            Err(e)
                if command.is_none()
                    && !self.setup
                    && e.raw_os_error() == Some(nix::libc::EOPNOTSUPP) =>
            {
                self.skip_empty = true;
                eprintln!(
                    "Wi-Fi driver rejected an empty reply. Skipping these replies for this controller until reconnect."
                );
                Ok(())
            }
            // The nonblocking socket can reject a submission under load.
            // Keep the command for the next poll. An empty response expires
            // with this window. Neither should interrupt fresh input.
            Err(e) if tx_rejected(&e) => {
                if let Some(cmd) = command {
                    self.pending.get_mut().push_front(cmd);
                }
                Ok(())
            }
            other => other,
        }
    }
}

// The slot, link key and all ordinary output are released immediately.
// Only this sealed command can outlive its association, for one wake.
struct PowerOff {
    frame: Vec<u8>,
    until: Instant,
}

struct Wifi<T> {
    mac: Mac,
    scan: Vec<u8>,
    selected: usize,
    io: T,
    indicator: Option<Arc<AtomicU8>>,
    peers: BTreeMap<u8, Peer>,
    power_offs: BTreeMap<Mac, PowerOff>,
    pairing_support: [pairing::Support; 2],
    delivery: pairing::Delivery,
    #[cfg(test)]
    trial_peers: Option<Vec<Mac>>,
    #[cfg(test)]
    trial_start: Option<Instant>,
    ack_window: Option<u8>,
    stopping: bool,
    shared: bool,
}

impl<T: Air> Wifi<T> {
    fn new(mac: Mac, scan: Vec<u8>, io: T) -> Self {
        Self {
            mac,
            scan,
            selected: 0,
            io,
            indicator: None,
            peers: BTreeMap::new(),
            power_offs: BTreeMap::new(),
            pairing_support: [pairing::Support::ApOnly; 2],
            delivery: pairing::Delivery::default(),
            #[cfg(test)]
            trial_peers: None,
            #[cfg(test)]
            trial_start: None,
            ack_window: None,
            stopping: false,
            shared: false,
        }
    }

    // A management response is specific to this request and channel.
    // Never queue a stale reply or stall other players waiting to retry.
    fn send(&self, peer: Mac, kind: u16, body: &[u8]) -> io::Result<bool> {
        Ok(self.submit(peer, kind, body)?.is_some())
    }

    fn submit(&self, peer: Mac, kind: u16, body: &[u8]) -> io::Result<Option<u64>> {
        match self.io.management(&wire::frame(kind, self.mac, peer, body)) {
            Ok(cookie) => Ok(Some(cookie)),
            // A missing netlink response leaves submission uncertain. Wait
            // for a fresh request from the pad instead of replaying the frame.
            Err(e) if tx_rejected(&e) || e.kind() == io::ErrorKind::TimedOut => Ok(None),
            Err(e) => {
                eprintln!("Xbox management reply rejected: {e}");
                Err(e)
            }
        }
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    fn confirm_channel(&mut self, guard: &interface::Guard) {
        if let Some(next) = guard.take_transition() {
            // The AP stayed up. Keep the peers, keys and sequence numbers.
            // Only offline operation may select a different channel later.
            let channel = self.r.channel();
            self.r.selected = 0;
            match next {
                interface::Transition::Independent(scan) => {
                    debug_assert_eq!(scan.first(), Some(&channel));
                    self.r.shared = false;
                    self.optimizer = (scan.len() > 1).then(super::channels::Optimizer::default);
                    self.r.scan = scan;
                    self.passive = None;
                }
                interface::Transition::Shared => {
                    self.r.shared = true;
                    self.r.scan = vec![channel];
                    self.optimizer = None;
                    self.passive = Some(Default::default());
                }
            }
        }
        if let Some(watch) = &guard.watch {
            let live = (!self.r.shared || self.passive.is_some())
                && self.clients.0.values().any(super::Client::connected);
            watch.controller(live.then(|| self.r.channel()));
        }
        if let Some(passive) = &self.passive {
            guard.playing.store(
                !self.read_only && self.clients.0.values().any(super::Client::input_ready),
                Ordering::Relaxed,
            );
            if let Some(quality) = passive.stats.quality {
                guard.quality.store(quality as u8, Ordering::Relaxed);
            }
            return;
        }
        let confirmed = &guard.confirmed_channel;
        let channel = self.r.channel();
        if confirmed.load(Ordering::Relaxed) != channel
            && self.clients.0.values().any(super::Client::input_ready)
        {
            self.r.scan[..=self.r.selected].rotate_right(1);
            self.r.selected = 0;
            confirmed.store(channel, Ordering::Relaxed);
        }
    }

    // The stock radio has no firmware queue for sleeping pads. Supersede
    // outstanding work and deliver shutdown in each pad's own wake windows.
    fn prepare_sleep(&mut self) -> io::Result<()> {
        // The wake listener can take over only a closed beacon. Cancel
        // pairing before draining outputs so no invitation survives sleep.
        if self.pair.opened_at.is_some() || self.pair.candidate.is_some() {
            self.end_pairing(status::PairingFeedback::Cancelled)?;
        }
        for peer in self.r.peers.values_mut() {
            peer.pending.get_mut().clear();
            peer.stalled.set(false);
        }
        for (&id, client) in &mut self.clients.0 {
            client.stop_outputs(id, self.r);
        }
        self.request_power_off()?;
        self.r.stopping = true;
        Ok(())
    }

    fn sleep_packet(&mut self, bytes: &mut [u8], now: Instant) -> io::Result<()> {
        let Ok(frame) = frames::parse(bytes, self.r.mac, self.r.io.generic_card()) else {
            return Ok(());
        };
        // Accept only wake windows. Never admit a new station, advance a
        // handshake or publish input while waiting at the sleep barrier.
        if !matches!(frame.kind, Kind::Poll { .. } | Kind::Data(..))
            || !self
                .r
                .peers
                .values()
                .any(|p| p.mac == frame.peer && !p.pending.borrow().is_empty())
        {
            return Ok(());
        }
        // receive_wifi already handles QoS polls and verifies CCMP. Data
        // opens a window only after the usual per-TID replay check.
        if let Some(Event::Gip(id, mac, true, _, _, pn)) = self.receive_wifi(frame, None, now)?
            && let Some(client) = self.clients.matched(id, mac, now)
            && client.link == super::Link::Encrypted
            && client.fresh(pn)
            && let Some(peer) = self.r.peers.get_mut(&id)
        {
            peer.respond(&self.r.io, now)?;
        }
        Ok(())
    }

    fn receive_wifi<'a>(
        &mut self,
        Incoming {
            peer, signal, kind, ..
        }: Incoming<'a>,
        cookie: Option<u64>,
        now: Instant,
    ) -> io::Result<Option<Event<'a>>> {
        let Some((&slot, station)) = self.r.peers.iter_mut().find(|(_, p)| p.mac == peer) else {
            if matches!(kind, Kind::Poll { .. } | Kind::Data(..)) {
                self.r.io.rejected(Rejection::UnknownPeer);
            }
            return Ok(None);
        };
        let event = match kind {
            // The first TID 7 frame precedes the discovery probe. The
            // adapter starts its replies at the regular TID 1 polls.
            Kind::Poll { tid, seq, retry } => {
                // One poll grants one receive window, even if the radio
                // sends several copies before hearing our ACK.
                if station.last_poll.replace((tid, seq)) == Some((tid, seq)) && retry {
                    self.r.io.rejected(Rejection::RepeatPoll);
                    return Ok(None);
                }
                station.polls = station.polls.saturating_add(1);
                if station.polls != 1 || tid != 7 || !station.pending.get_mut().is_empty() {
                    station.respond(&self.r.io, now)?;
                    if let Some(client) = self.clients.0.get_mut(&slot) {
                        client.rx_stats.wake(now);
                    }
                }
                None
            }
            Kind::Disconnect => Some(Event::Disassociate(slot, peer)),
            Kind::Confirm => Some(Event::Encrypt(slot, peer)),
            Kind::Sent(Reply::Encryption, acked) => {
                let Some(client) = self.clients.matched(slot, peer, now) else {
                    return Ok(None);
                };
                let EncryptionReply::AwaitingAck(pending) = station.encryption_reply.get() else {
                    return Ok(None);
                };
                if cookie.is_some_and(|id| id != pending) {
                    return Ok(None);
                }
                station.encryption_reply.set(EncryptionReply::Closed);
                // Even one accepted CCMP packet proves the pad switched.
                // Retry only the management reply, leaving discovery intact.
                if !acked && client.awaiting_metadata() && client.counters.is_none() {
                    let generic = self.r.io.generic_card();
                    if !generic {
                        eprintln!(
                            "Slot {slot} · No acknowledgment for encryption reply. Retrying once."
                        );
                    }
                    // Keep potentially blocking log writes out of the reply window.
                    let accepted = self.r.send(peer, 0x70, &wire::ENCRYPT_CONFIRM)?;
                    if generic {
                        let outcome = if accepted { "submitted" } else { "unconfirmed" };
                        eprintln!(
                            "Slot {slot} · No acknowledgment for encryption reply. One retry {outcome}."
                        );
                    }
                }
                None
            }
            Kind::Data(header, body) if header[1] & 0x40 != 0 => {
                let Some(key) = &station.key else {
                    self.r.io.rejected(Rejection::NoKey);
                    return Ok(None);
                };
                let Some((pn, data)) = key.open(header, body) else {
                    self.r.io.rejected(Rejection::InvalidProtected);
                    return Ok(None);
                };
                Some(Event::Gip(slot, peer, true, data, signal, Some(pn)))
            }
            Kind::Data(header, body) if station.key.is_none() => {
                // The monitor can see retries that a normal station would
                // suppress. They are not a new wake window or a new GIP
                // message. A first copy may itself have the retry bit set.
                let tid = usize::from(header[24] & 15);
                let seq = u16::from_le_bytes([header[22], header[23]]) >> 4;
                if header[1] & 8 != 0 && station.last_setup_seq[tid] == Some(seq) {
                    self.r.io.rejected(Rejection::RepeatSetup);
                    return Ok(None);
                }
                station.last_setup_seq[tid] = Some(seq);
                // An original Xbox One pad can answer START with a primary
                // report even when the separate active status was lost. Its
                // contents never reach the gamepad. Only start authentication
                // after accepted metadata and an actual START submission.
                if station.start_sent
                    && matches!(body, [0x20, 0, _, 14, ..])
                    && body.len() == 18
                    && let Some(client) = self.clients.matched(slot, peer, now)
                    && matches!(client.link, super::Link::Open { .. })
                    && let Some(ep) = client.endpoints.get_mut(&0)
                    && ep
                        .identity
                        .is_some_and(crate::gip::Identity::original_xbox_one)
                {
                    let route = super::Route {
                        id: slot,
                        index: 0,
                        transmit: &|bytes| self.r.gip(slot, peer, false, bytes),
                    };
                    ep.acknowledge_start(&route)?;
                }
                Some(Event::Gip(slot, peer, false, body, signal, None))
            }
            Kind::Data(..) => {
                self.r.io.rejected(Rejection::UnexpectedClear);
                None
            }
            _ => None,
        };
        Ok(event)
    }
}

impl<T: Air> Wireless for Wifi<T> {
    fn channel(&self) -> u8 {
        self.scan[self.selected]
    }
    fn usb_stats(&self) -> Option<crate::usb::Stats> {
        None
    }
    fn led(&self, mode: u8) -> io::Result<()> {
        if let Some(indicator) = &self.indicator {
            indicator.store(mode, Ordering::Relaxed);
        }
        Ok(())
    }
    fn alternatives(&self) -> impl Iterator<Item = u8> {
        self.scan[self.selected + 1..]
            .iter()
            .chain(&self.scan[..self.selected])
            .copied()
    }
    fn tune(&mut self, channel: u8, pairing: bool) -> io::Result<()> {
        if self.peers.is_empty() && self.channel() != channel {
            let next = self
                .scan
                .iter()
                .position(|&ch| ch == channel)
                .ok_or_else(|| io::Error::other("unavailable Xbox channel"))?;
            // A directed pairing hint belongs to the AP about to be stopped.
            self.release_pairing_peer()?;
            self.io.tune(channel, pairing)?;
            self.selected = next;
        }
        Ok(())
    }
    fn restore_preferred_channel(&mut self) -> io::Result<()> {
        self.tune(self.scan[0], false)
    }
    fn pairing(&self, enabled: bool) -> io::Result<()> {
        self.io.beacon(enabled)
    }
    fn pair(&mut self, peer: Mac) -> io::Result<bool> {
        self.submit_pairing(peer)
    }
    fn release_pairing_peer(&mut self) -> io::Result<()> {
        if let Some(peer) = self.delivery.station {
            match self.io.pairing_station(peer, false) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            self.delivery.station = None;
        }
        Ok(())
    }
    fn associate(&mut self, id: u8, peer: Mac) -> io::Result<bool> {
        if self.delivery.station == Some(peer) {
            self.release_pairing_peer()?;
        }
        if !self.send(peer, 0x10, &wire::ASSOC_RESPONSE)? {
            return Ok(false);
        }
        self.peers.insert(id, Peer::new(self.mac, peer));
        Ok(true)
    }
    fn disassociate(&self, peer: Mac) -> io::Result<()> {
        // Always finish local teardown even if the peer cannot be notified.
        self.send(peer, 0xa0, &[1, 0]).map(drop)
    }
    fn power_off_unpaired(&mut self, id: u8, peer: Mac, packet: &[u8]) -> io::Result<()> {
        let station = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        let mut frame = station.encode(self.mac, true, packet)?;
        frame[22..24].copy_from_slice(&station.sequence.get().to_le_bytes());
        self.power_offs.insert(
            peer,
            PowerOff {
                frame,
                until: Instant::now() + Duration::from_millis(250),
            },
        );
        Ok(())
    }
    fn remove(&mut self, id: u8) -> io::Result<()> {
        if let Some(peer) = self.peers.remove(&id)
            && self.io.generic_card()
            && peer.setup
            && !self.stopping
        {
            eprintln!(
                "Slot {id} · Wi-Fi setup ended on channel {} · {} · {} polls",
                self.channel(),
                peer.setup_stage(),
                peer.polls
            );
        }
        Ok(())
    }
    fn received(&mut self, id: u8, at: Instant, data: &[u8]) -> io::Result<()> {
        // Session has already checked the link state and replay counter.
        if let Some(peer) = self.peers.get_mut(&id) {
            if (peer.setup || data.first() == Some(&4)) && peer.setup_window(data) {
                self.ack_window = Some(id);
            } else {
                peer.respond(&self.io, at)?;
            }
        }
        Ok(())
    }
    fn install_key(&mut self, id: u8, key: &[u8; 16], pn: u64) -> io::Result<()> {
        let station = self
            .peers
            .get_mut(&id)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        if station.key.is_some() {
            return Err(io::Error::other("duplicate Wi-Fi link key installation"));
        }
        station.key = Some(ccmp::Key::new(key, pn)?);
        Ok(())
    }
    fn enable_encryption(&self, id: u8, peer: Mac) -> io::Result<bool> {
        let Some(station) = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer && p.key.is_some())
        else {
            return Err(io::Error::other("missing Wi-Fi link key"));
        };
        let Some(cookie) = self.submit(peer, 0x70, &wire::ENCRYPT_CONFIRM)? else {
            return Ok(false);
        };
        // A successfully submitted response to a repeated request already
        // replaces the first reply. Never rearm its automatic retry.
        station
            .encryption_reply
            .set(match station.encryption_reply.get() {
                EncryptionReply::Unsent => EncryptionReply::AwaitingAck(cookie),
                _ => EncryptionReply::Closed,
            });
        // The pad has accepted Security Complete. Retire its cleartext
        // retries but keep protected traffic on a duplicate confirmation.
        station
            .pending
            .borrow_mut()
            .retain(|cmd| cmd.frame[1] & 0x40 != 0);
        Ok(true)
    }
    fn gip(&self, id: u8, peer: Mac, secure: bool, data: &[u8]) -> io::Result<()> {
        let station = self
            .peers
            .get(&id)
            .filter(|p| p.mac == peer)
            .ok_or_else(|| io::Error::other("unknown Wi-Fi controller"))?;
        let encode = || station.encode(self.mac, secure, data);
        if self.stopping {
            return station.transmit(&self.io, &mut encode()?);
        }
        let mut pending = station.pending.borrow_mut();
        // GIP's retry clock starts when it submits a fragment. If the pad
        // misses several wake windows, the original can still be queued.
        // Keep its place, and allow normal retries once it has left the queue.
        if !secure
            && matches!(data, [6, ..])
            && pending
                .iter()
                .any(|cmd| cmd.frame[1] & 0x40 == 0 && cmd.frame.get(26..) == Some(data))
        {
            return Ok(());
        }
        let identify = matches!(data, [4, SYSTEM, _, 0]);
        let kind = match *data {
            // A full gamepad motor update replaces all earlier levels,
            // including a failed submission still awaiting a wake window.
            // A stop never expires. Other endpoints keep their own output.
            [
                9,
                endpoint @ 0..=15,
                _,
                9,
                0,
                15,
                _,
                _,
                _,
                _,
                length,
                delay,
                repeats,
            ] if secure => {
                pending.retain(|cmd| !matches!(cmd.kind, CommandKind::Rumble { endpoint: other, .. } if other == endpoint));
                let expires = (length != 0).then(|| {
                    let ticks = (u64::from(length) + u64::from(delay)) * (1 + u64::from(repeats));
                    Instant::now() + Duration::from_millis(ticks * crate::gamepad::RUMBLE_TICK_MS)
                });
                CommandKind::Rumble { endpoint, expires }
            }
            [
                1,
                SYSTEM,
                sequence,
                9,
                0,
                command @ (4 | 6),
                SYSTEM,
                ..,
                lo,
                hi,
            ] if data.len() == 13 => {
                // Only one fragmented transfer can make progress per endpoint.
                // Retire stale offsets, but preserve completed ACKs for other
                // messages. Append in packet-number order with a fresh nonce.
                let partial = lo != 0 || hi != 0;
                pending.retain(|c| {
                    !matches!(c.kind,
                        CommandKind::SetupAck { command: cmd, sequence: seq, partial: unfinished }
                            if cmd == command && (seq == sequence || partial && unfinished)
                    )
                });
                CommandKind::SetupAck {
                    command,
                    sequence,
                    partial,
                }
            }
            [5, SYSTEM, _, 1, state @ (0 | 1)] if secure => {
                // Each protected metadata retry starts with Pause. Replace
                // any unfinished round before queuing Pause/Start/Identify.
                if state == 1 && station.setup {
                    Command::retire_discovery(&mut pending);
                }
                CommandKind::Discovery
            }
            _ if identify => {
                // Plain discovery starts at Identify, without a preceding Pause.
                if !secure {
                    Command::retire_discovery(&mut pending);
                }
                CommandKind::Discovery
            }
            _ => CommandKind::Other,
        };
        if pending.len() + 1 + usize::from(identify) > MAX_PENDING {
            // A missing peer must never block the others or cause the
            // whole session to exit. Retire just its link on the next tick.
            station.stalled.set(true);
            pending.clear();
        } else if !station.stalled.get() {
            // Only primary Identify gets a second wake window. Seal both
            // copies in order with distinct packet numbers. A response
            // cancels the second copy without reclaiming its number.
            let frame = encode()?;
            let retry = identify.then(encode).transpose()?;
            pending.push_back(Command { frame, kind });
            if let Some(frame) = retry {
                pending.push_back(Command {
                    frame,
                    kind: CommandKind::IdentifyRetry(data[2]),
                });
            }
        }
        Ok(())
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    fn wifi_packet(&mut self, bytes: &mut [u8], now: Instant) -> io::Result<()> {
        match frames::parse(bytes, self.r.mac, self.r.io.generic_card()) {
            Ok(frame) => self.wifi_frame(frame, None, now),
            Err(reason) => {
                self.r.io.rejected(reason);
                Ok(())
            }
        }
    }

    fn wifi_status(&mut self, report: feedback::Report, now: Instant) -> io::Result<()> {
        self.wifi_frame(
            Incoming {
                peer: report.peer,
                signal: None,
                mhz: None,
                kind: Kind::Sent(report.reply, report.acked),
            },
            Some(report.cookie),
            now,
        )
    }

    fn wifi_frame(
        &mut self,
        frame: Incoming<'_>,
        cookie: Option<u64>,
        now: Instant,
    ) -> io::Result<()> {
        // The monitor socket survives AP restarts. A queued request from the
        // previous channel must not reserve an invitation or hold up a scan.
        if self.r.peers.is_empty()
            && self.r.scan.len() > 1
            && frame
                .mhz
                .is_some_and(|mhz| u32::from(mhz) != interface::frequency(self.r.channel()))
        {
            self.r.io.rejected(Rejection::OldChannel);
            return Ok(());
        }
        let peer = frame.peer;
        // The isolated hardware trial may only answer the owner's pads.
        // Enrollment still starts empty and verifies the full credential.
        #[cfg(test)]
        if self
            .r
            .trial_peers
            .as_ref()
            .is_some_and(|peers| !peers.contains(&peer))
        {
            return Ok(());
        }
        if let Some(off) = self.r.power_offs.get(&peer) {
            // The key is gone. Use only the wake timing, never process
            // input or let the old session survive a new association.
            match frame.kind {
                Kind::Data(header, body) if header[1] & 0x40 == 0 || body.len() < 16 => {
                    return Ok(());
                }
                Kind::Poll { .. } | Kind::Data(..) if now < off.until => {
                    match self.r.io.transmit(&off.frame, false) {
                        Ok(()) => {
                            self.r.power_offs.remove(&peer);
                            println!("Sent power-off to the unpaired controller");
                        }
                        Err(e) if tx_rejected(&e) => (),
                        Err(e) => return Err(e),
                    }
                    return Ok(());
                }
                Kind::Pair { .. }
                | Kind::Associate { .. }
                | Kind::Reassociate
                | Kind::Disconnect => {
                    self.r.power_offs.remove(&peer);
                }
                _ => (),
            }
        }
        let invited = self.pair.candidate == Some(peer)
            && self.bonds.invited(peer, now)
            && self.clients.existing_slot(peer).is_none();
        let event = match frame.kind {
            Kind::Sent(Reply::Pairing(tx), acked) if invited => {
                return self.pairing_status(peer, tx, acked, cookie, now);
            }
            Kind::Sent(stage @ (Reply::Association | Reply::Reassociation), acked)
                if self.clients.existing_slot(peer).is_some() =>
            {
                if !acked {
                    eprintln!("Controller did not acknowledge the {stage:?} reply.");
                }
                None
            }
            Kind::Sent(Reply::Metadata { sequence, request }, acked) => {
                if let Some(id) = self.clients.existing_slot(peer)
                    && let Some(station) = self.r.peers.get_mut(&id)
                {
                    if acked {
                        station.acknowledge_identify(sequence, request);
                    } else {
                        eprintln!(
                            "Slot {id} · Controller did not acknowledge the metadata request."
                        );
                    }
                }
                None
            }
            Kind::Pair { sequence, retry } => {
                return self.pairing_request(peer, sequence, retry, frame.signal, now, invited);
            }
            Kind::Associate { power_on: true } if !self.bonds.admits(peer, now) => {
                // No association response or admission before sync.
                return self.prepare_early_reply(peer, now);
            }
            Kind::Associate { .. } => {
                // Until the first poll or Hello, a duplicate can mean the
                // AP reply was lost. Answer without renewing the slot or
                // resetting discovery. Later requests use normal admission.
                if let Some(id) = self.clients.existing_slot(peer)
                    && let Some(station) = self.r.peers.get(&id)
                    && station.polls == 0
                    && self.clients.0[&id].endpoints.is_empty()
                    && matches!(self.clients.0[&id].link, super::Link::Open { deadline } if now < deadline)
                    && self.bonds.admits(peer, now)
                {
                    self.r.send(peer, 0x10, &wire::ASSOC_RESPONSE)?;
                    return Ok(());
                }
                Some(Event::Associate(peer))
            }
            // During a gap the pad probes and requests reassociation before
            // starting over. A management frame never resets the keys, CCMP
            // counters, input device or the deadline for fresh traffic.
            Kind::Reassociate if self.clients.existing_slot(peer).is_some() => {
                self.r.send(peer, 0x30, &wire::ASSOC_RESPONSE)?;
                None
            }
            Kind::Probe
                if self
                    .clients
                    .existing_slot(peer)
                    .is_none_or(|slot| self.clients.0[&slot].link == super::Link::Encrypted) =>
            {
                let pairing = self.pair.accepts(now)
                    || (invited && self.pair.retry_beacon.is_some_and(|b| now < b.until));
                let admitted = self.bonds.admits(peer, now);
                if !pairing && !admitted {
                    return Ok(());
                }
                // Once reserved, only the candidate sees a directed retry
                // invitation. A probe never grants admission.
                let beacon = wire::beacon_frame(self.r.mac, self.r.channel(), pairing);
                // Unpaired probes cannot hold the scan on one channel.
                if self.r.send(peer, 0x50, &beacon[24..])? && admitted {
                    self.pair.activity(now);
                }
                None
            }
            _ => self.receive_wifi(frame, cookie, now)?,
        };
        if let Some(event) = event {
            self.handle(Some(event), now)?;
            // Association ends delivery retries even if this link drops.
            // A pad can remember this address without hearing our reply.
            if invited && self.clients.existing_slot(peer).is_some() {
                self.pairing_associated(now)?;
            }
            if let Some(id) = self.r.ack_window.take()
                && let Some(station) = self.r.peers.get_mut(&id)
            {
                // Only the current sender's packet can still be useful. An
                // ignored response leaves its pending retry intact.
                let current = self
                    .clients
                    .0
                    .get(&id)
                    .and_then(|c| c.endpoints.get(&0))
                    .and_then(|ep| ep.tx.as_ref())
                    .and_then(crate::gip::Reliable::pending_packet);
                station.pending.get_mut().retain(|cmd| {
                    cmd.security_fragment()
                        .is_none_or(|fragment| Some(fragment) == current)
                });
                station.respond(&self.r.io, now)?;
            }
        }
        Ok(())
    }

    // Signal a loss of established input to the shared-radio guard only
    // when reception times out. Failed setup and local teardown are unrelated.
    fn expire_wifi(&mut self, now: Instant) -> io::Result<bool> {
        let expired: Vec<_> = self
            .r
            .power_offs
            .iter()
            .filter_map(|(&mac, off)| (now >= off.until).then_some(mac))
            .collect();
        for mac in expired {
            self.r.power_offs.remove(&mac);
            eprintln!("Unpaired controller missed the power-off request. Turn it off manually.");
            self.r.disassociate(mac)?;
        }
        self.expire_pairing_delivery(now)?;
        // Idle pads still exchange QoS polls. Only fresh authenticated data
        // or a poll can extend the lifetime of an encrypted link.
        let mut timed_out = false;
        let mut still_connected = false;
        let competing = self.r.shared && self.r.peers.len() > 1;
        for slot in 1..=super::MAX_SLOTS {
            let (Some(peer), Some(client)) =
                (self.r.peers.get_mut(&slot), self.clients.0.get_mut(&slot))
            else {
                continue;
            };
            if peer.stalled.get() {
                self.link_lost(slot, "Wi-Fi controller transmit queue full")?;
            } else if matches!(client.link, super::Link::Open { .. })
                && client.endpoints.is_empty()
                && now.saturating_duration_since(peer.last_seen) >= Duration::from_secs(4)
            {
                // Before Hello there is no metadata or handshake timer.
                // A silent association would block discovery for a minute.
                let mac = peer.mac;
                self.r.disassociate(mac)?;
                self.remove(slot, "Wi-Fi controller silent before Hello")?;
            } else if client.link == super::Link::Encrypted
                && now.saturating_duration_since(peer.last_seen) >= Duration::from_secs(2)
            {
                timed_out |= client.connected() && client.retirement().is_none();
                self.signal_lost(slot, "Wi-Fi controller stopped responding", now)?;
            } else if client.connected() {
                still_connected = true;
                peer.setup = false;
                peer.next_empty.get_or_insert(now);
                client.rx_stats.sample_wifi(now);
            } else if competing && peer.start_sent {
                // Leave airtime for simultaneous handshakes after START.
                // Keep the setup rate and ACK handling through discovery.
                peer.next_empty.get_or_insert(now);
            }
        }
        Ok(timed_out && !still_connected)
    }
}

impl Session<'_, Wifi<socket::Socket>> {
    fn listen(
        &mut self,
        stop: &AtomicBool,
        guard: &interface::Guard,
        mut control: Option<&mut control_socket::Server>,
        status: &mut status::Server,
        mut observe: impl FnMut(&Self, Instant) -> io::Result<bool>,
    ) -> io::Result<()> {
        let mut inhibitor = power::Inhibitor::default();
        let mut next_power = Instant::now();
        let mut data = [0; 4096];
        while !stop.load(Ordering::Relaxed) && !guard.ended() {
            let now = Instant::now();
            if guard.button.swap(false, Ordering::Relaxed) {
                self.handle(Some(Event::Button), now)?;
            }
            let maintenance_due = now >= next_power;
            let prioritize_input = maintenance_due && self.r.io.generic_card();
            if maintenance_due {
                if Path::new(power::SLEEP).is_dir() {
                    self.prepare_sleep()?;
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !stop.load(Ordering::Relaxed)
                        && !guard.ended()
                        && Instant::now() < deadline
                        && self
                            .r
                            .peers
                            .values()
                            .any(|p| !p.pending.borrow().is_empty())
                    {
                        if let Some(n) = self.r.io.read(&mut data, power::POLL)? {
                            self.sleep_packet(&mut data[..n], Instant::now())?;
                        }
                    }
                    return Ok(());
                }
                if self.expire_wifi(now)? {
                    guard.controller_timeout.store(true, Ordering::Relaxed);
                }
                if observe(self, now)? {
                    return Ok(());
                }
                if !prioritize_input {
                    self.maintenance(&mut inhibitor, now);
                }
                self.confirm_channel(guard);
                next_power = now + power::POLL;
            }
            // On generic cards, give one already queued packet its wake window
            // before maintenance touches the filesystem or sleep inhibitor.
            // Never wait for traffic when that work is due.
            let timeout = if prioritize_input {
                Duration::ZERO
            } else {
                self.poll_timeout(now)
            };
            match self.r.io.read_input(&mut data, timeout)? {
                Some(socket::Input::Monitor(n)) => {
                    self.wifi_packet(&mut data[..n], Instant::now())?;
                    self.r.io.finish_input();
                }
                Some(socket::Input::Status(report)) => self.wifi_status(report, Instant::now())?,
                None => (),
            }
            if prioritize_input {
                self.maintenance(&mut inhibitor, Instant::now());
            }
            self.tick()?;
            let now = Instant::now();
            self.service(control.as_deref_mut(), Some(status), now)?;
        }
        Ok(())
    }
}
