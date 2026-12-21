//! Reserve the radio identity, run a session and release resources in
//! order, including on a receiver handoff or suspend.
use super::*;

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

pub(super) fn run(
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
    let mut status = status::Server::bind(port)?;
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
    // A best-effort 5 GHz move can change the initial channel. Publish
    // only the verified final plan and keep history available for selection.
    let channel = plan.scan[0];
    let scan = plan.scan.clone();
    let saved = match plan.mode {
        Mode::Share if !start.read_only() => Some(saved::Channel::load(&bonds, native)),
        _ => saved,
    }
    .map(|channel| saved::Writer {
        channel,
        radio: native,
        history: plan.history.take(),
    });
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
    if radio.io.policy().diagnostics && std::env::var("XAX_WIFI_TIMING").as_deref() == Ok("1") {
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
        session.passive = Some(crate::session::channels::Passive::default());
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
                crate::session::gamepads::WIFI_HANDOFF
            } else {
                crate::session::gamepads::GRACE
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
        let interfaces = radio.into_interfaces()?;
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
