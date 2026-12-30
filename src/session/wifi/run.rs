// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Reserve the radio identity, run a session and release resources in
//! order, including on a receiver handoff or suspend.
use super::*;
use crate::session::ReconnectChannel;

// Either the USB control thread or the monitor can observe removal first.
// This only tells us to stop writing. The owner verifies the USB enumeration
// separately before turning a session error into a successful service exit.
pub(crate) fn receiver_offline(error: &io::Error) -> bool {
    usb::disconnected(error)
        || socket::capture_ended(error)
        || error.raw_os_error() == Some(nix::libc::ENXIO)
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
        (&adapter.port, None),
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

// A per-mode hint can be older than the radio's last input, including
// when a read-only session borrowed the dongle's confirmed channel.
fn startup_hint(
    mode: Mode,
    scan: &mut [u8],
    reconnect: &mut Option<ReconnectChannel>,
    hint: Option<adaptive::Profile>,
) -> Option<adaptive::Profile> {
    let profile = hint?;
    if mode == Mode::Dedicated(None) && *reconnect != Some(ReconnectChannel::Confirmed) {
        let first = mode.prefer_saved(scan, Some(profile.channel));
        if reconnect.is_some() {
            *reconnect = Some(first);
        }
    }
    (profile.channel == scan[0]).then_some(profile)
}

#[test]
fn confirmed_saved_channels_override_older_settings_even_without_a_writer() {
    use adaptive::{Profile, Reply, Tx};
    let hint = Profile {
        channel: 1,
        go: true,
        down: false,
        tx: Tx::Fixed,
        play: Default::default(),
        reply: Reply::Ap,
    };
    let mut scan = [36, 40, 1];
    let mut first = Some(ReconnectChannel::Confirmed);
    let mode = Mode::Dedicated(None);
    assert_eq!(startup_hint(mode, &mut scan, &mut first, Some(hint)), None);
    assert_eq!(scan, [36, 40, 1]);
    first = Some(ReconnectChannel::Candidate);
    assert_eq!(
        startup_hint(Mode::Independent, &mut scan, &mut first, Some(hint)),
        None
    );
    assert_eq!(scan, [36, 40, 1]);
    assert_eq!(
        startup_hint(mode, &mut scan, &mut first, Some(hint)),
        Some(hint)
    );
    assert_eq!(scan[0], 1);
    assert_eq!(first, Some(ReconnectChannel::Confirmed));
}

pub(super) fn run(
    plan: Plan,
    name: &str,
    (port, watcher): (&str, Option<&watcher::Watcher>),
    start: Start,
    pause: bool,
    stop: &AtomicBool,
    role: Role<'_>,
) -> io::Result<Option<u8>> {
    let mut service = Service {
        port,
        watcher,
        held: None,
    };
    let phy = plan.phy;
    let parent = plan.parent;
    let preference = plan.preference.clone();
    let result = run_once(plan, name, &mut service, start, pause, stop, role);
    // Keep the station guard across this one retry. Dropping it can
    // otherwise take Wi-Fi back to 6 GHz and force another roam.
    let Some((wifi, connection)) = service.held.as_mut() else {
        return result;
    };
    roam::wait_for_removal(phy)?;
    if stop.load(Ordering::Relaxed)
        || Path::new(power::SLEEP).is_dir()
        || crate::watch::dongle_present(&usb::adapters()?)
    {
        return Ok(None);
    }
    if !connection.same_station()? {
        return Err(station_changed());
    }
    let mut retry = Plan::inspect(name, Mode::Share, false).inspect_err(|e| {
        if reception_stalled(e) || is_station_change(e) {
            connection.suppress_return();
        }
    })?;
    if retry.phy != phy || retry.parent != parent || !retry.direct_share(*wifi) {
        return Err(station_changed());
    }
    retry.preference = preference;
    println!("Falling back to shared Wi-Fi channel {wifi}.");
    run_once(
        retry,
        name,
        &mut service,
        start,
        pause,
        stop,
        Role::Supplement,
    )
}

struct Service<'a> {
    port: &'a str,
    watcher: Option<&'a watcher::Watcher>,
    held: Option<(u8, roam::SharedConnection)>,
}

fn run_once(
    mut plan: Plan,
    name: &str,
    service: &mut Service<'_>,
    start: Start,
    pause: bool,
    stop: &AtomicBool,
    role: Role<'_>,
) -> io::Result<Option<u8>> {
    let (port, watcher) = (service.port, service.watcher);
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
    let mut lowered;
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
    let (saved, mut reconnect) = plan.prepare_channels(start, &bonds, native);
    let mut status = match watcher {
        Some(service) => service.session()?,
        None => status::Server::bind(port)?,
    };
    let shared_radio = plan.mode == Mode::Share;
    let shared_mode = plan.mode.is_shared();
    let cancelled = || stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).is_dir();
    if cancelled() {
        return Ok(None);
    }
    let mode = plan.mode;
    let tx = plan.tx;
    let pinned = matches!(start, Start::TestWake | Start::Triggers) || plan.wake.is_some();
    let adapt = if pinned {
        adaptive::Permissions::PINNED
    } else {
        plan.setup.adapt
    };
    let policy = plan.setup.policy;
    let cache = adapt
        .learn
        .then(|| adaptive::Cache::open(&plan, native, &bonds))
        .flatten();
    let preferred = cache
        .as_ref()
        .map(|c| c.profiles(&bonds, tx))
        .unwrap_or_default();
    let cooling = cache
        .as_ref()
        .map(|c| c.cooling(&bonds))
        .unwrap_or_default();
    let profile = preferred
        .iter()
        .map(|&(_, p)| p)
        .find(|p| plan.scan.contains(&p.channel));
    let first = if adapt.channel {
        startup_hint(mode, &mut plan.scan, &mut reconnect, profile)
    } else {
        profile.filter(|p| p.channel == plan.scan[0])
    };
    // Release an idle desktop station before AP creation. Declare the
    // guards above the owner so teardown runs in the inverse order.
    let dedicated = matches!(mode, Mode::Dedicated(_));
    paused = (dedicated && pause)
        .then(|| nm::Pause::start(name, plan.parent, plan.phy))
        .transpose()?;
    lowered = if adapt.station && first.map_or(policy.lower_idle_station, |p| p.down) {
        nm::Lowered::start(name, plan.parent, plan.phy)?
    } else {
        None
    };
    let down = adapt.station && !interface::interface_up(&Path::new("/sys/class/net").join(name))?;
    if cancelled() {
        return Ok(None);
    }
    shared = match service.held.take() {
        Some((_, connection)) if connection.same_station()? => Some(connection),
        Some(_) => return Err(station_changed()),
        None => plan.prepare_share(name)?,
    };
    if cancelled() {
        return Ok(None);
    }
    // A roam may have changed the channel. Only use a matching, currently
    // legal hint. Explicit channels and the station's primary always win.
    let stalled = cache.as_ref().and_then(|c| c.stalled_role(plan.scan[0]));
    let preferred_go = stalled.map(|go| !go).or_else(|| {
        preferred
            .iter()
            .find(|(_, p)| p.down == down && p.channel == plan.scan[0])
            .map(|(_, p)| p.go)
    });
    if adapt.role
        && preferred_go.is_some_and(|go| go != plan.is_go())
        && let Err(e) = plan.alternate_role()
    {
        if is_station_change(&e) {
            return Err(e);
        }
        eprintln!("Saved Wi-Fi role unavailable ({e}). Using the current plan.");
    }
    let supplement = matches!(role, Role::Supplement);
    let yield_card = || -> io::Result<bool> {
        Ok(cancelled() || (supplement && crate::watch::dongle_present(&usb::adapters()?)))
    };
    let wifi = plan.scan[0];
    let may_split = plan.allow_audio_split
        && start == Start::Automatic
        && supplement
        && stalled.is_none()
        && !bonds.paired().is_empty();
    // The station scan can outlast a USB receiver's reservation timeout.
    // Yield during the wait on confirmed hotplug and recheck before setup.
    let split = may_split
        && plan.try_audio_split(|plan, channels, scan| {
            audio_channels::split_channel(plan, &bonds, native, channels, scan, || {
                yield_card().unwrap_or(false)
            })
        });
    if may_split && yield_card()? {
        return Ok(None);
    }
    // A two-frequency session must neither use nor overwrite ordinary
    // role, delivery, timing or independent audio profiles.
    let mut split_history = None;
    let (cache, preferred, cooling) = if split {
        split_history = plan.history.take();
        (None, Vec::new(), Vec::new())
    } else {
        (cache, preferred, cooling)
    };
    let policy = plan.setup.policy;
    let channel = match mode {
        Mode::Share if !start.read_only() && !split => Some(saved::Channel::load(&bonds, native)),
        _ => saved,
    };
    let recover =
        policy.wake_recovery && !pinned && !split && !matches!(mode, Mode::Receiver { .. });
    let cold = recover
        && matches!(start, Start::Saved | Start::Automatic)
        && std::env::var("XAX_WIFI_COLD_TIMING").as_deref() == Ok("1");
    let timings = (recover && !cold)
        .then(|| profiles::Store::open(name, tx))
        .flatten();
    let samples = timings
        .as_ref()
        .map(|store| store.load(&bonds))
        .unwrap_or_default();
    let go = plan.is_go();
    if mode == Mode::Independent
        && reconnect == Some(ReconnectChannel::Candidate)
        && profiles::Sample::prefer_five(&samples, &mut plan.scan, go)
    {
        reconnect = Some(ReconnectChannel::Confirmed);
    }
    let previous_channel = plan.scan[0];
    let (audio_channels, audio) = if split {
        (None, None)
    } else {
        audio_channels::Learning::open(&mut plan, start, &bonds, native, reconnect)
    };
    let audio_fallback = (plan.scan[0] != previous_channel).then_some(previous_channel);
    let saved = (!start.read_only() && (channel.is_some() || cache.is_some() || timings.is_some()))
        .then(|| saved::Writer {
            audio,
            timings,
            channel,
            cache,
            radio: native,
            history: plan.history.take(),
        });
    let pairing_support = plan.setup.pairing;
    let trigger = plan.wake;
    let phy = plan.phy;
    cleanup = (shared.is_none() && !matches!(role, Role::Receiver(..))).then(|| InterfaceCleanup {
        phy,
        wait: shared_mode || paused.is_some() || lowered.is_some(),
    });
    let planned_channel = plan.scan[0];
    let (interfaces, scan, go) = if !split
        && (adapt.role || adapt.channel || audio_fallback.is_some())
    {
        if yield_card()? {
            return Ok(None);
        }
        let started = plan
            .start_card(native, audio_fallback, yield_card)
            .inspect_err(|e| {
                if (reception_stalled(e) || is_station_change(e))
                    && let Some(guard) = &mut shared
                {
                    guard.suppress_return();
                }
            });
        match started {
            Err(e) if e.kind() == io::ErrorKind::Interrupted && yield_card()? => return Ok(None),
            other => other?,
        }
    } else {
        if split && yield_card()? {
            return Ok(None);
        }
        let scan = plan.scan.clone();
        let go = plan.is_go();
        let interfaces = match plan.start() {
            Err(e) if split && (interface::rejection(&e).is_some() || is_shared_fallback(&e)) => {
                if let Some(history) = &mut split_history {
                    history.remember_split(wifi, scan[0], passive::SplitOutcome::Refused);
                }
                service.held = shared.take().map(|connection| (wifi, connection));
                return Err(if is_shared_fallback(&e) {
                    e
                } else {
                    shared_fallback(e)
                });
            }
            other => other?,
        };
        (interfaces, scan, go)
    };
    let channel = scan[0];
    let io = socket::Socket::bind(interfaces, mac)?;
    // The status socket already reserves this port. Only accept commands
    // once the session can process them without waiting for a roam.
    let mut control = control_socket::Server::new(control_socket::adapter(port)?)?;
    let channels = io.interfaces.channels.clone();
    let mut radio = Wifi::new(mac, scan, io);
    radio.audio_channels = audio_channels;
    // Only extend the trial if the driver accepted that exact channel.
    // A retry on the original channel keeps its existing reconnect wait.
    if let Some(wait) = &mut reconnect {
        let first = radio.begin_audio_trial();
        if channel != previous_channel {
            *wait = first;
        }
    }
    if recover {
        radio.stations.replies = reply_station::Station::new(policy, tx);
        radio.profiles = Some(profiles::Profiles::new(mode, go, down, samples));
    }
    // A cold comparison bypasses the timing store entirely. A no-preset run
    // can still learn and reuse verified timings across service restarts.
    if pinned {
        radio.wake_timing = recovery::Mode::Fixed;
    } else if cold || (recover && std::env::var("XAX_WIFI_NO_PRESET").as_deref() == Ok("1")) {
        radio.wake_timing = recovery::Mode::Cold;
        println!("Wi-Fi timing comparison · controller presets off");
    }
    if !pinned && let Err(e) = radio.io.observe_replies(mac) {
        eprintln!("Wi-Fi reply timing will use controller feedback only: {e}");
    }
    if radio.io.policy().diagnostics && std::env::var("XAX_WIFI_TIMING").as_deref() == Ok("1") {
        radio.io.enable_timing(mac);
    }
    if adapt.delivery || adapt.pairing || adapt.timing || adapt.learn || adapt.channel {
        radio.adaptive = Some(
            adaptive::Adaptive::for_card(mode, policy, tx, go, down, preferred)
                .with_cooling(cooling),
        );
    }
    radio.shared = shared_radio;
    radio.pairing_support = pairing_support;
    if let Role::Receiver(Some(controls), _) = &role {
        radio.indicator = Some(controls.indicator());
    }
    let now = Instant::now();
    let mut session = Session::new(&mut radio, start == Start::Triggers, now, bonds);
    if let Some(previous) = audio_fallback
        && channel == planned_channel
        && let Some(opt) = &mut session.optimizer
    {
        opt.audio_change(previous, channel, now);
    }
    let mut trial = (start == Start::TestWake).then(|| wake::Trial::new(now));
    let mut split_watch = split.then(|| {
        let shared = split_history.as_ref().and_then(|h| h.baseline(wifi));
        audio_channels::SplitWatch::new(now, shared)
    });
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
    // A systemd receiver can yield at the same safe point as the card
    // watcher. A missing diagnostic listener must never prevent normal use.
    let receiver_pause = (matches!(role, Role::Receiver(..))
        && start == Start::Normal
        && std::env::var_os("INVOCATION_ID").is_some())
    .then(|| {
        watcher::Pause::bind(port)
            .inspect_err(|e| eprintln!("Receiver diagnostics unavailable ({e})"))
            .ok()
    })
    .flatten();
    let diagnostics = watcher.map(|w| &w.diagnostics).or(receiver_pause.as_ref());
    let receiver = matches!(role, Role::Receiver(..));
    let result = channels.guard(role, saved, &mut shared, |guard| {
        // Foreground and diagnostic runs can also use Role::Supplement.
        guard
            .protect_scans
            .store(start == Start::Automatic, Ordering::Relaxed);
        if let Some(service) = watcher {
            service.live();
        }
        let result = session.listen(stop, guard, Some(&mut control), &mut status, |s, now| {
            if diagnostics.is_some_and(|service| {
                service.pause(stop, || {
                    s.r.stations.installing()
                        || !s.r.stations.power_offs.is_empty()
                        || s.reconnects
                            .0
                            .iter()
                            .any(|p| p.pad.as_ref().is_some_and(|pad| now < pad.until))
                        || s.snapshot(now).busy_for_diagnostics()
                })
            }) {
                return Ok(true);
            }
            if let Some(watch) = &mut split_watch {
                watch.check(s, now)?;
            }
            match &mut trial {
                Some(test) => test.observe(s, now),
                None => Ok(false),
            }
        });
        if let Some(service) = watcher {
            service.publish(status::WifiState::Recovering);
        }
        // The last report can arrive just before shutdown or a handoff.
        session.confirm_channel(guard);
        result
    });
    let release = session.r.close_reply_station();
    let outputs_safe = release.is_ok();
    let result = if split && result.as_ref().is_err_and(is_shared_fallback) {
        if outputs_safe {
            service.held = shared.take().map(|connection| (wifi, connection));
        }
        release.and(result)
    } else {
        result.and(release)
    };
    if let (Some(history), Some(watch)) = (&mut split_history, &split_watch)
        && let Some(outcome) = watch.outcome(&result)
    {
        history.remember_split(wifi, channel, outcome);
    }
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
        // A disconnected receiver cannot deliver motor or LED commands.
        // Still park the Linux devices below for the Wi-Fi handoff.
        if outputs_safe && (!receiver || !result.as_ref().is_err_and(receiver_offline)) {
            for (&id, client) in &mut session.clients.0 {
                client.stop_outputs(id, session.r);
            }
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
            if let Some(guard) = &mut lowered {
                guard.restore()?;
            }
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
