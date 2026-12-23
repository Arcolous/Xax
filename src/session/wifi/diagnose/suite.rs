//! One station, profile reservation and optional shared connection for the
//! whole run. Every comparison gets fresh temporary interfaces and session.
use super::*;
use evidence::Assessment;
use interface::{Link, fixture::Selection};
use nm::Lowered;
use std::collections::{BTreeSet, VecDeque};
use std::os::unix::process::CommandExt;

// Check again after the service handoff. The active plan can be narrower
// than the initial survey. A requested channel must never silently fall back.
fn first_channel(scan: &[u8], requested: Option<u8>) -> io::Result<u8> {
    requested
        .or_else(|| scan.first().copied())
        .filter(|ch| scan.contains(ch))
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "diagnostic channel unavailable"))
}

// Captured Xbox receivers have a fixed delivery policy. Keep it constant
// across bands. A successful trial already gets a reconnect. Allow just
// one retry after an associated failure, never a new pairing after saving.
struct ReceiverTrials {
    next_band: Option<u8>,
    repeated: bool,
}
impl ReceiverTrials {
    fn new(scan: &[u8], first: u8) -> Self {
        let preferred = if first <= 14 { 36 } else { 1 };
        let next_band = scan
            .iter()
            .copied()
            .filter(|&ch| pairing::band(ch) != pairing::band(first))
            .min_by_key(|ch| *ch != preferred);
        Self {
            next_band,
            repeated: false,
        }
    }

    fn next(&mut self, goal: Goal, pass: bool, associated: bool) -> Option<(Goal, Option<u8>)> {
        if !self.repeated && (pass || associated && goal == Goal::Saved) {
            self.repeated = true;
            return Some((if pass { Goal::Reconnect } else { goal }, None));
        }
        self.repeated = false;
        Some((
            if goal == Goal::Reconnect {
                Goal::Saved
            } else {
                goal
            },
            Some(self.next_band.take()?),
        ))
    }
}

// Track effective plans rather than variant names. A rate comparison on
// a GO is distinct from the same comparison on a conventional AP.
struct Attempts {
    baseline: Config,
    other_band: Option<u8>,
    adaptive: bool,
    progress: u8,
    rejected: [bool; 2],
    rejected_radios: BTreeSet<(bool, u8, bool)>,
    queue: VecDeque<(Variant, Config)>,
    tried: Vec<Config>,
}

impl Attempts {
    fn new(baseline: Config, other_band: Option<u8>, adaptive: bool) -> Self {
        Self {
            baseline,
            other_band,
            adaptive,
            progress: 0,
            rejected: [false; 2],
            rejected_radios: BTreeSet::new(),
            queue: VecDeque::from([(Variant::Baseline, baseline)]),
            tried: Vec::new(),
        }
    }

    fn next(&mut self) -> Option<(Variant, Config)> {
        if self.tried.len() >= 6 {
            return None;
        }
        let trial = self.queue.pop_front()?;
        self.tried.push(trial.1);
        Some(trial)
    }

    fn reconnect(&mut self, variant: Variant, config: Config) {
        self.tried.clear();
        self.queue.clear();
        self.progress = 0;
        self.queue.push_back((
            variant,
            Config {
                prepare_first_pairing: false,
                ..config
            },
        ));
    }

    fn reject_role(&mut self, go: bool) {
        self.rejected[usize::from(go)] = true;
        self.queue.retain(|(_, pending)| pending.go != go);
    }

    fn compare(&mut self, a: &Assessment, cause: End, caps: Selection) {
        use Variant::*;
        let Some(current) = a.config else { return };
        if self.adaptive {
            if a.inconclusive_delivery() || a.last_failure_is_terminal() {
                self.queue.clear();
                return;
            }
            // Startup and association replies precede any data rate choice.
            // Changing rates cannot repair either refusal on this role.
            if cause == End::Error && (!a.radio || a.association_refused()) {
                if current.shared {
                    self.reject_role(current.go);
                } else {
                    // A dedicated role may still work on another band or
                    // after lowering the idle station. Only veto this tuple.
                    let key = current.radio();
                    self.rejected_radios.insert(key);
                    self.queue.retain(|(_, c)| c.radio() != key);
                }
            }
            if a.progress() < self.progress {
                return;
            }
            if a.progress() > self.progress {
                self.progress = a.progress();
                self.queue.clear();
            }
        }
        for variant in a.comparisons(cause, caps) {
            let mut base = if self.adaptive {
                current
            } else {
                self.baseline
            };
            // A comparison changes the conditions under which pacing was
            // measured. Only the exact reconnect can carry that preference.
            base.play = calibration::Play::default();
            match variant {
                OtherRole => base.go = !base.go,
                StationDown => base.up = false,
                OtherBand => {
                    let Some(channel) = self.other_band else {
                        continue;
                    };
                    base.channel = channel;
                    // A new band has its own pairing routes. Do not carry
                    // a monitor or station trial to an unsupported band.
                    let band = pairing::band(channel);
                    base.monitor_retry = caps.monitor_retry[band];
                    base.temporary_station = caps.temporary_station[band];
                    base.prepare_first_pairing = caps.prepare_first_pairing;
                    base.monitor_first = false;
                }
                _ => (),
            }
            let config = if self.adaptive {
                base.change(caps, a.goal, variant)
            } else {
                Config::select(
                    caps,
                    a.goal,
                    variant,
                    base.shared,
                    base.go,
                    base.channel,
                    base.up,
                )
            };
            let Some(config) = config else { continue };
            if !self.rejected[usize::from(config.go)]
                && !self.rejected_radios.contains(&config.radio())
                && !self.tried.contains(&config)
                && !self.queue.iter().any(|(_, c)| *c == config)
            {
                self.queue.push_back((variant, config));
            }
        }
    }
}

// Only live, verified trials can offer a preference. A replay never
// receives the controller address or access to the state directory.
fn observation(a: &Assessment, peer: Mac) -> Option<adaptive::Observation> {
    let config = a.config?;
    if (config.shared && (!config.up || !a.station_receiving()))
        || a.last_failure_is_terminal()
        || a.grade(End::Done) != Grade::Pass
        || a.goal == Goal::Radio
        || a.host_fallback
        || (config.play != calibration::Play::default() && a.pacing.is_none())
    {
        return None;
    }
    let reply = a.enrollment.confirmed_reply();
    let tx = if config.driver_uapsd {
        adaptive::Tx::Uapsd
    } else if config.driver_rate {
        adaptive::Tx::DriverRate
    } else {
        adaptive::Tx::Fixed
    };
    Some(adaptive::Observation {
        enrolled_at: None,
        outcome: adaptive::Outcome::Input(a.input_ms()),
        peer,
        profile: adaptive::Profile {
            go: config.go,
            channel: config.channel,
            down: !config.up,
            play: config.play,
            tx,
            reply: reply.unwrap_or_default(),
        },
        reply_confirmed: reply.is_some(),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Unit {
    Inactive,
    Failed,
    Active(i32),
    Stopping,
}

impl Unit {
    fn parse(properties: &str) -> io::Result<Self> {
        let property = |name: &str| properties.lines().find_map(|line| line.strip_prefix(name));
        let pid = property("MainPID=").and_then(|p| p.parse::<i32>().ok());
        match (property("ActiveState="), pid) {
            (Some("inactive"), Some(0)) => Ok(Self::Inactive),
            (Some("failed"), Some(0)) => Ok(Self::Failed),
            (Some("active"), Some(pid)) if pid > 0 => Ok(Self::Active(pid)),
            (Some("deactivating"), _) => Ok(Self::Stopping),
            _ => Err(io::Error::other(
                "cannot confirm a stable Xax Wi-Fi service state",
            )),
        }
    }

    fn read(unit: &str) -> io::Result<Self> {
        let state = Command::new("systemctl")
            .args([
                "show",
                "-p",
                "ActiveState",
                "-p",
                "MainPID",
                "-p",
                "LoadState",
                unit,
            ])
            .output()?;
        let properties = String::from_utf8_lossy(&state.stdout);
        if properties.lines().any(|line| line == "LoadState=not-found") {
            return Ok(Self::Inactive);
        }
        if !state.status.success() {
            return Err(io::Error::other(format!("cannot inspect {unit}")));
        }
        Self::parse(&properties)
    }
}

struct Paused {
    unit: String,
    // USB receivers are independent of the selected computer Wi-Fi card.
    // A manually started card can have an empty selection.
    selection: Option<BTreeSet<String>>,
}

struct Service(Option<Paused>);
impl Service {
    fn pause(name: &str, port: &str, receiver: Option<&usb::Adapter>) -> io::Result<Self> {
        if !Path::new("/run/systemd/system").is_dir() {
            return Ok(Self(None));
        }
        let unit = match receiver {
            Some(adapter) => receiver::unit(adapter)?,
            None => toggle::escape(&[toggle::TEMPLATE, name])?,
        };
        let lock = toggle::lock_changes()?;
        let pid = match Unit::read(&unit)? {
            Unit::Inactive | Unit::Failed => return Ok(Self(None)),
            Unit::Active(pid) => pid,
            Unit::Stopping => return Err(io::ErrorKind::ResourceBusy.into()),
        };
        let selection = receiver.is_none().then(toggle::enabled).transpose()?;
        watcher::request_pause(port, pid)?;
        drop(lock);
        println!("Pausing the idle Xax Wi-Fi service.");
        // Wait for ExecStopPost to finish restoring the network. Never issue
        // a stop by unit name, which could affect a replacement process.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match Unit::read(&unit)? {
                Unit::Inactive => return Ok(Self(Some(Paused { unit, selection }))),
                Unit::Active(current) if current == pid => (),
                Unit::Stopping => (),
                _ => return Err(io::Error::other(format!("{unit} did not stop cleanly"))),
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("waiting for {unit} to stop"),
                ));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    fn restore(&mut self) -> io::Result<bool> {
        let Some(Paused { unit, selection }) = self.0.take() else {
            return Ok(false);
        };
        let _lock = toggle::lock_changes()?;
        if let Some(previous) = selection
            && toggle::enabled()? != previous
        {
            println!("Wi-Fi selection changed. Leaving {unit} stopped.");
            return Ok(false);
        }
        if !Command::new("systemctl")
            .args(["start", &unit])
            .process_group(0)
            .status()?
            .success()
        {
            return Err(io::Error::other(format!("could not start {unit}")));
        }
        Ok(true)
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("{e}");
        }
    }
}

pub(super) struct Suite<'a> {
    name: &'a str,
    adapter: Option<&'a usb::Adapter>,
    path: PathBuf,
    parent: u32,
    mode: Mode,
    stop: &'a AtomicBool,
    policy: RadioPolicy,
    tx: hardware::TxCapabilities,
    selected: Selection,
    target: Option<Mac>,
    motors: bool,
    unsafe_restart: bool,
    pub(super) calibrate: bool,
}

struct Run<'a> {
    profile: Mac,
    port: &'a str,
    observations: &'a mut Vec<adaptive::Observation>,
    phy: u32,
    link: (u32, u64),
    baseline: u8,
    server: &'a mut status::Server,
    shared: &'a mut Option<roam::SharedConnection>,
}

impl<'a> Suite<'a> {
    pub fn new(
        name: &'a str,
        mode: Mode,
        adapter: Option<&'a usb::Adapter>,
        stop: &'a AtomicBool,
        policy: RadioPolicy,
        tx: hardware::TxCapabilities,
        selected: Selection,
    ) -> io::Result<Self> {
        let path = Path::new("/sys/class/net").join(name);
        Ok(Self {
            name,
            adapter,
            parent: match mode {
                Mode::Receiver { ifindex, .. } => ifindex,
                _ => interface::index(&path)?,
            },
            path,
            mode,
            stop,
            policy,
            tx,
            selected,
            target: None,
            motors: false,
            unsafe_restart: false,
            calibrate: false,
        })
    }
    fn validate(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed)
            || Path::new(power::SLEEP).try_exists()?
            || (self.adapter.is_none() && crate::watch::dongle_present(&usb::adapters()?))
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if let Some(adapter) = self.adapter {
            receiver::validate(adapter, self.name, self.parent)?;
        }
        let link = interface::link(&self.path)?;
        if interface::index(&self.path)? != self.parent
            || !matches!(
                (self.mode, link),
                (Mode::Share, Link::Connected)
                    | (
                        Mode::Dedicated(_) | Mode::Receiver { .. },
                        Link::Disconnected
                    )
            )
        {
            return Err(station_changed());
        }
        Ok(())
    }
    pub fn run(&mut self, log: &mut Log, goal: Goal, channel: Option<u8>) -> io::Result<()> {
        log.checked(Step::Station, self.validate())?;
        let port = self
            .adapter
            .map_or_else(|| format!("wifi:{}", self.name), |a| a.port.clone());
        let mut service = log.checked(
            Step::Service,
            Service::pause(self.name, &port, self.adapter),
        )?;
        let restore = service.0.is_some();
        log.check(
            Step::Service,
            if restore { Grade::Pass } else { Grade::Skipped },
            Reason::Complete,
        )?;
        let result = self.active(log, &port, goal, channel);
        let observer_cleanup = log.release_observer();
        if result.as_ref().is_err_and(reception_stalled) {
            self.unsafe_restart = true;
        }
        if let Some(adapter) = self.adapter
            && restore
            && receiver::validate(adapter, self.name, self.parent).is_err()
        {
            service.0.take();
            log.check(Step::RestoreService, Grade::Skipped, Reason::StationChanged)?;
        } else if self.unsafe_restart && service.0.take().is_some() {
            eprintln!("Xax Wi-Fi remains stopped. Check Wi-Fi before restarting the service.");
            log.check(Step::RestoreService, Grade::Skipped, Reason::Stalled)?;
        } else if restore {
            if log.checked(Step::RestoreService, service.restore())? {
                log.check(Step::RestoreService, Grade::Pass, Reason::Complete)?;
            } else {
                log.check(Step::RestoreService, Grade::Skipped, Reason::StationChanged)?;
            }
        }
        if let Err(e) = &result {
            log.error(Step::Planning, e)?;
        }
        if self.motors && !self.stop.load(Ordering::Relaxed) {
            ui::section("Motor feedback");
            println!("  Answer y for yes, n for no, or press Enter if unsure.");
            for (step, prompt) in [
                (Step::Rumble, "Did the left and right grips pulse in order?"),
                (
                    Step::Triggers,
                    "Did the left and right triggers pulse in order?",
                ),
            ] {
                let grade = match answer(prompt, Some(self.stop))?.as_str() {
                    "y" | "yes" => Grade::Pass,
                    "n" | "no" => Grade::Fail,
                    _ => Grade::Inconclusive,
                };
                log.check(step, grade, Reason::Reported)?;
            }
        }
        result.and(observer_cleanup)
    }

    fn active(
        &mut self,
        log: &mut Log,
        port: &str,
        mut goal: Goal,
        channel: Option<u8>,
    ) -> io::Result<()> {
        self.validate()?;
        let mut server = log.checked(Step::Reservation, status::Server::bind(port))?;
        let pause = if self.adapter.is_some() {
            false
        } else if self.mode == Mode::Share {
            if log.checked(
                Step::NetworkManager,
                nm::Sharing::default().next(&self.path, self.name),
            )? != nm::Decision::Start(Mode::Share)
            {
                return Err(station_changed());
            }
            false
        } else {
            match log.checked(
                Step::NetworkManager,
                nm::dedicated(self.name, Link::Disconnected),
            )? {
                nm::Action::Wait => return Err(station_changed()),
                nm::Action::Pause => true,
                nm::Action::Leave => false,
            }
        };
        let mut plan = Plan::inspect(self.name, self.mode, false)?;
        if plan.setup.policy != self.policy || plan.tx != self.tx {
            return Err(station_changed());
        }
        let phy = plan.phy;
        let native = plan.mac;
        let dir = Bonds::state_dir()?;
        let profile = if self.adapter.is_some() {
            native
        } else {
            log.checked(Step::Profile, saved::automatic(&dir, plan.mac))?
        };
        let _identity = log.checked(Step::Reservation, control_socket::reserve(profile))?;
        let bonds = log.checked(Step::Profile, Bonds::open(profile))?;
        log.add(Evidence::Profile {
            empty: bonds.paired().is_empty(),
        })?;
        let device = self.adapter.map_or(dir, usb::Adapter::sysfs);
        let active = power::try_active_lock(&device, Path::new(power::SLEEP))?
            .ok_or_else(|| io::Error::from(io::ErrorKind::Interrupted))?;
        if self.calibrate && goal == Goal::Saved && bonds.paired().is_empty() {
            println!("  No saved controller for this profile. Calibration skipped.");
            return log.check(Step::Profile, Grade::Skipped, Reason::NoProfile);
        }
        if goal == Goal::Saved && bonds.paired().is_empty() {
            println!(
                "No saved controller. Running radio checks only. Choose pairing on the next run to add one."
            );
            log.check(Step::Profile, Grade::Skipped, Reason::NoProfile)?;
            goal = Goal::Radio;
        }
        if goal != Goal::Radio
            && let Err(e) = crate::check_inputs()
        {
            if self.calibrate {
                return log.checked(Step::Inputs, Err(e));
            }
            log.error(Step::Inputs, &e)?;
            println!("Controller setup is unavailable. Running radio checks only.");
            goal = Goal::Radio;
        }
        if self.adapter.is_none() {
            plan.use_saved(profile)?;
        }
        plan.prepare_channels(Start::Saved, &bonds, native);
        self.validate()?;
        let mut paused = log.checked(
            Step::NetworkManager,
            pause
                .then(|| nm::Pause::start(self.name, self.parent, plan.phy))
                .transpose(),
        )?;
        let mut shared = log.checked(Step::Prepare, plan.prepare_share(self.name))?;
        let mut observations = Vec::new();
        let cache = (plan.setup.adapt.learn && goal != Goal::Radio)
            .then(|| adaptive::Cache::open(&plan, native, &bonds))
            .flatten();
        let result = (|| {
            self.validate()?;
            let link = interface::connection(&self.path)?;
            if self.mode == Mode::Share {
                let _capture = Capture::start();
                let check =
                    interface::isolation::compare(self.name, &plan, self.stop, || log.flush());
                match check {
                    Ok(true) => log.check(Step::Isolation, Grade::Pass, Reason::Complete)?,
                    Ok(false) => log.check(Step::Isolation, Grade::Skipped, Reason::Unavailable)?,
                    Err(e) => {
                        let stalled = e.kind() == io::ErrorKind::TimedOut || reception_stalled(&e);
                        if stalled {
                            self.unsafe_restart = true;
                            if let Some(g) = &mut shared {
                                g.session_ended(&Err(io::ErrorKind::TimedOut.into()), true);
                            }
                        }
                        log.error(Step::Isolation, &e)?;
                        if stalled
                            || is_station_change(&e)
                            || e.kind() == io::ErrorKind::Interrupted
                        {
                            return Err(e);
                        }
                        // A role creation failure is also tested in the normal
                        // driver path, where the alternate role can be tried.
                        roam::wait_for_removal(phy)?;
                        self.validate()?;
                    }
                }
            } else {
                log.check(Step::Isolation, Grade::Skipped, Reason::Ineligible)?;
            }
            let mut run = Run {
                profile,
                port,
                observations: &mut observations,
                phy,
                baseline: first_channel(
                    &plan.scan,
                    channel.or_else(|| {
                        (self.adapter.is_some() && log.trace.is_some() && goal != Goal::Radio)
                            .then(|| [1, 36].into_iter().find(|ch| plan.scan.contains(ch)))
                            .flatten()
                    }),
                )?,
                link,
                server: &mut server,
                shared: &mut shared,
            };
            self.trials(log, &mut run, goal, plan)
        })();
        let removed = roam::wait_for_removal(phy);
        let restored = shared.as_mut().map_or(Ok(()), |guard| guard.restore());
        let resumed = paused.as_mut().map_or(Ok(()), |guard| guard.restore());
        if let Err(e) = removed.and(restored).and(resumed) {
            self.unsafe_restart = true;
            log.error(Step::Cleanup, &e)?;
            return Err(e);
        }
        log.check(Step::Cleanup, Grade::Pass, Reason::Complete)?;
        // Do not hold an observer through settings or feedback prompts.
        log.release_observer()?;
        result?;
        drop(active);
        if let Some(mut cache) = cache
            && let [first, second] = observations.as_slice()
            && first.peer == second.peer
            && first.profile.same_radio(second.profile)
            && first.profile.tx == second.profile.tx
            && first.profile.play == second.profile.play
            && !self.stop.load(Ordering::Relaxed)
            && !Path::new(power::SLEEP).try_exists()?
        {
            println!("  Verified encrypted input on both connections.");
            if self.mode == Mode::Share {
                println!("  The Wi-Fi station received traffic on both runs.");
            }
            ui::profile(first.profile);
            if matches!(
                answer(
                    "Remember these settings for this controller on this card? [y/N]",
                    Some(self.stop)
                )?
                .as_str(),
                "y" | "yes"
            ) {
                self.validate()?;
                if let Some(saved) = Bonds::open(profile)?.paired().get(&first.peer) {
                    for observation in &mut observations {
                        observation.enrolled_at = saved.enrolled_at;
                    }
                    cache.store(observations)?;
                    println!("  Saved the verified Wi-Fi settings for this mode.");
                }
            }
        } else if self.calibrate {
            println!(
                "  No settings saved. Saving requires two matching verified connections and a writable card profile."
            );
        }
        Ok(())
    }

    fn trials(
        &mut self,
        log: &mut Log,
        run: &mut Run,
        mut goal: Goal,
        plan: Plan,
    ) -> io::Result<()> {
        let shared = self.mode == Mode::Share;
        let baseline = Config::select(
            self.selected,
            goal,
            Variant::Baseline,
            shared,
            plan.is_go(),
            run.baseline,
            interface::interface_up(&self.path)?,
        )
        .ok_or(io::ErrorKind::Unsupported)?;
        let other_band = plan
            .scan
            .iter()
            .copied()
            .find(|&ch| pairing::band(ch) != pairing::band(run.baseline));
        let mut attempts = Attempts::new(baseline, other_band, self.selected.adaptive_setup);
        let mut comparison = (self.adapter.is_some() && log.trace.is_some() && goal != Goal::Radio)
            .then(|| ReceiverTrials::new(&plan.scan, baseline.channel));
        if let Some(c) = &comparison {
            if let Some(other) = c.next_band {
                println!(
                    "  Comparing channels {} and {other} with up to two connections on each.",
                    baseline.channel
                );
            } else {
                println!(
                    "  Only one band is available. Checking repeatability on channel {}.",
                    baseline.channel
                );
            }
        }
        let mut first = Some(plan);
        let mut verified = false;
        let mut chosen_timing = None;
        while let Some((variant, config)) = attempts.next() {
            self.validate()?;
            if interface::connection(&self.path)? != run.link {
                return Err(station_changed());
            }
            if attempts.tried.len() > 1 {
                println!("  Trying another setting. Stay with the same controller.");
            }
            if !log.prepare_observer(config.channel, false, self.stop)? {
                return Ok(());
            }
            log.begin(goal, variant)?;
            let _capture = Capture::start();
            let mut lowered = None;
            let outcome = (|| {
                if !config.up && baseline.up {
                    if self.mode == Mode::Share {
                        return Ok(End::Ineligible);
                    }
                    lowered = Some(
                        Lowered::start(self.name, self.parent, run.phy)?
                            .ok_or(io::ErrorKind::Unsupported)?,
                    );
                }
                let plan = match first.take() {
                    Some(p) => p,
                    None => {
                        let mut p = Plan::inspect(self.name, self.mode, false)?;
                        if p.phy != run.phy
                            || p.setup.policy != self.policy
                            || p.tx != self.tx
                            || !p.scan.contains(&run.baseline)
                        {
                            return Err(station_changed());
                        }
                        if self.adapter.is_none() {
                            p.use_saved(run.profile)?;
                        } else if p.mac != run.profile {
                            return Err(station_changed());
                        }
                        p
                    }
                };
                self.attempt(log, run, goal, config, plan)
            })();
            let removed = roam::wait_for_removal(run.phy);
            let restored = lowered.as_mut().map_or(Ok(()), Lowered::restore);
            if let Err(e) = removed.and(restored) {
                self.unsafe_restart = true;
                log.error(Step::Cleanup, &e)?;
                log.end(End::Error)?;
                return Err(e);
            }
            let cause = match outcome {
                Ok(c) => c,
                Err(ref e) => {
                    let cause = if reception_stalled(e) {
                        self.unsafe_restart = true;
                        End::Stalled
                    } else if is_station_change(e) {
                        End::Changed
                    } else if e.kind() == io::ErrorKind::Interrupted {
                        End::Interrupted
                    } else if (!attempts.adaptive || variant == Variant::StationDown)
                        && e.kind() == io::ErrorKind::Unsupported
                        && variant != Variant::Baseline
                    {
                        End::Ineligible
                    } else {
                        End::Error
                    };
                    if cause != End::Ineligible {
                        log.error(Step::Comparison, e)?;
                    }
                    cause
                }
            };
            let a = log.end(cause)?;
            let config = a.config.unwrap_or(config);
            if matches!(
                cause,
                End::Interrupted | End::Stalled | End::Changed | End::Approval
            ) {
                return outcome.map(drop);
            }
            if cause == End::Ineligible {
                if attempts.adaptive && a.config.is_none() && variant == Variant::OtherRole {
                    if config.shared {
                        attempts.reject_role(config.go);
                    } else {
                        attempts.rejected_radios.insert(config.radio());
                        attempts.queue.retain(|(_, c)| c.radio() != config.radio());
                    }
                }
                continue;
            }
            if attempts.adaptive
                && let Err(e) = &outcome
                && !a.retryable_error(e)
            {
                return outcome.map(drop);
            }
            let pass = a.grade(cause) == Grade::Pass;
            let mut consistent = true;
            if goal != Goal::Reconnect {
                chosen_timing = a.pacing;
            } else if pass && let Some(first) = chosen_timing {
                consistent = a.pacing.is_some_and(|sample| {
                    sample.play == first.play && sample.consistent_with(first)
                });
                if !consistent {
                    println!("  Timing did not hold on reconnect. Keeping the previous settings.");
                }
            }
            if attempts.adaptive
                && pass
                && consistent
                && let Some(peer) = self.target
                && let Some(setting) = observation(&a, peer)
            {
                run.observations.push(setting);
            }

            if goal == Goal::Reconnect {
                log.check(
                    Step::Reconnect,
                    a.grade(cause),
                    if pass {
                        Reason::Complete
                    } else {
                        Reason::MissingEvidence
                    },
                )?;
                if pass && comparison.is_none() {
                    break;
                }
            }
            if a.first.is_some() && goal != Goal::Reconnect {
                log.check(
                    Step::Motion,
                    if a.active {
                        Grade::Pass
                    } else {
                        Grade::Inconclusive
                    },
                    if a.active {
                        Reason::Complete
                    } else {
                        Reason::NoSignal
                    },
                )?;
            }
            if let Some(c) = &mut comparison {
                if a.last_failure_is_terminal() || !a.radio || cause == End::Error {
                    return outcome.map(drop);
                }
                verified |= pass;
                let saved = goal == Goal::Pair
                    && a.enrollment.authorized()
                    && self.target.is_some_and(|m| {
                        Bonds::open(run.profile).is_ok_and(|b| b.paired().contains_key(&m))
                    });
                if saved {
                    goal = Goal::Saved
                }
                let Some((next_goal, channel)) = c.next(goal, pass, a.associations > 0) else {
                    break;
                };
                goal = next_goal;
                let mut next = config;
                if let Some(channel) = channel {
                    next.channel = channel;
                    println!("  Checking channel {channel} with the same controller.");
                }
                attempts.reconnect(
                    if channel.is_some() {
                        Variant::OtherBand
                    } else {
                        variant
                    },
                    next,
                );
                continue;
            }
            if pass {
                if goal != Goal::Radio && goal != Goal::Reconnect {
                    verified = true;
                    goal = Goal::Reconnect;
                    attempts.reconnect(variant, config);
                    continue;
                }
                break;
            }
            if a.last_failure_is_terminal() {
                break;
            }
            attempts.compare(&a, cause, self.selected);
            // A controller saved before this test is not evidence that
            // the invitation succeeded. Keep comparing pairing attempts
            // unless this trial actually authorized the credential.
            if goal == Goal::Pair
                && a.enrollment.authorized()
                && self.target.is_some_and(|m| {
                    Bonds::open(run.profile).is_ok_and(|b| b.paired().contains_key(&m))
                })
            {
                println!("  Pairing credential accepted. Testing the saved connection next.");
                goal = Goal::Saved;
            }
        }
        if !verified {
            log.check(Step::Reconnect, Grade::Skipped, Reason::MissingEvidence)?;
        }
        Ok(())
    }

    fn attempt(
        &mut self,
        log: &mut Log,
        run: &mut Run,
        goal: Goal,
        config: Config,
        mut plan: Plan,
    ) -> io::Result<End> {
        let channel = config.channel;
        if !plan.scan.contains(&channel) || interface::interface_up(&self.path)? != config.up {
            return Err(station_changed());
        }
        plan.scan = vec![channel];
        if plan.is_go() != config.go
            && let Err(error) = plan.alternate_role()
        {
            if error.kind() == io::ErrorKind::Unsupported && error.raw_os_error().is_none() {
                return Ok(End::Ineligible);
            }
            return Err(error);
        }
        let mut pairing_support = plan.setup.pairing;
        if self.adapter.is_none() {
            plan.setup.policy.delivery = if config.driver_uapsd {
                ControllerDelivery::DriverUapsd
            } else {
                ControllerDelivery::HostManaged
            };
            plan.setup.policy.driver_rate = config.driver_rate;
            plan.setup.policy.retry_missed_pairing = self.selected.retry_missed_pairing;
            plan.setup.policy.prepare_first_pairing = config.prepare_first_pairing;
            pairing_support[pairing::band(channel)] = config.pairing();
        }
        ui::settings(&config);
        log.add(Evidence::Plan { config })?;
        self.validate()?;
        let bonds = Bonds::open(run.profile)?;
        let calibrate = self.calibrate
            && plan.setup.adapt.timing
            && !config.driver_uapsd
            && goal != Goal::Radio;
        if self.calibrate && config.driver_uapsd {
            println!("  The driver handles empty replies. Checking setup and reconnect only.");
        }
        let interfaces = plan.start()?;
        step(Step::Bind);
        let mut socket = socket::Socket::bind(interfaces, run.profile)?;
        if calibrate {
            socket.observe_empty(run.profile)?;
        }
        socket.enable_timing(run.profile);
        socket.beacon(false)?;
        socket.interfaces.check()?;
        step(Step::Beacon);
        log.flush()?;
        let mut radio = Wifi::new(run.profile, vec![channel], socket);
        radio.shared = self.mode == Mode::Share;
        radio.calibrate = calibrate;
        radio.trial_play = config.play;
        radio.pairing_support = pairing_support;
        log.monitor(
            radio.io.interfaces.monitor,
            run.profile,
            channel,
            false,
            self.stop,
            |log, _| {
                trial::Trial {
                    goal,
                    target: &mut self.target,
                    motors: &mut self.motors,
                    stop: self.stop,
                    log,
                    server: run.server,
                    shared: run.shared,
                    name: self.name,
                    port: run.port,
                }
                .run(&mut radio, bonds)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Variant::*;
    use interface::fixture::simulated;

    #[test]
    fn capture_compares_even_successful_connections_and_bounds_failures() {
        let mut t = ReceiverTrials::new(&[1, 40, 36], 1);
        assert_eq!(
            t.next(Goal::Pair, true, true),
            Some((Goal::Reconnect, None))
        );
        assert_eq!(
            t.next(Goal::Reconnect, true, true),
            Some((Goal::Saved, Some(36)))
        );
        assert_eq!(t.next(Goal::Saved, false, true), Some((Goal::Saved, None)));
        assert_eq!(t.next(Goal::Saved, false, true), None);
        let mut t = ReceiverTrials::new(&[36, 11, 1], 36);
        assert_eq!(
            t.next(Goal::Saved, false, false),
            Some((Goal::Saved, Some(1)))
        );
        assert_eq!(
            t.next(Goal::Saved, true, true),
            Some((Goal::Reconnect, None))
        );
        assert_eq!(t.next(Goal::Reconnect, false, true), None);
        assert_eq!(
            ReceiverTrials::new(&[1, 6], 1).next(Goal::Pair, false, true),
            None
        );
    }

    #[test]
    fn receiver_first_channel_honors_the_request_and_keeps_the_other_band() -> io::Result<()> {
        let scan = [36, 1, 40, 6];
        assert_eq!(first_channel(&scan, None)?, 36);
        assert!(first_channel(&[], None).is_err());
        assert!(first_channel(&scan, Some(11)).is_err());
        let first = first_channel(&scan, Some(1))?;
        assert_eq!(first, 1);
        let mut caps = simulated().selection();
        caps.receiver = true;
        let config =
            Config::select(caps, Goal::Saved, Baseline, false, false, first, false).unwrap();
        let mut trials = Attempts::new(config, Some(36), false);
        let mut a = Assessment::new(Goal::Saved, Baseline, 0);
        a.observe(1, &Evidence::Plan { config });
        a.observe(2, &Evidence::Step { step: Step::Beacon });
        assert_eq!(trials.next(), Some((Baseline, config)));
        trials.compare(&a, End::Timeout, caps);
        assert_eq!(
            trials.next().map(|(v, c)| (v, c.channel)),
            Some((OtherBand, 36))
        );
        assert!(trials.next().is_none());
        Ok(())
    }

    #[test]
    #[ignore = "uses the private service manager in tests/wifi-toggle.sh"]
    fn idle_service_handoff() -> io::Result<()> {
        use std::thread;
        assert_eq!(
            std::env::var("XAX_TEST_PRIVATE_SERVICE").as_deref(),
            Ok("1")
        );
        let case = std::env::var("XAX_TEST_HANDOFF").unwrap();
        let adapter = (case == "receiver")
            .then(|| crate::find("1-2"))
            .transpose()?;
        let port = adapter.as_ref().map_or("wifi:wlsim", |a| a.port.as_str());
        let watcher = watcher::Watcher::bind(port)?;
        let stop = AtomicBool::new(false);
        let paused = thread::scope(|scope| {
            let request = scope.spawn(|| Service::pause("wlsim", port, adapter.as_ref()));
            while !request.is_finished() {
                if watcher.pause(&stop, || false) {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            drop(watcher);
            request.join().unwrap()
        });
        assert!(stop.load(Ordering::Relaxed));
        assert!(Path::new("/tmp/inactive").exists());
        if case == "failed-query" {
            assert!(paused.is_err());
            return Ok(());
        }
        let mut service = paused?;
        drop(status::Server::bind(port)?);
        match case.as_str() {
            "switch" => drop(service), // early return during a trial
            "off" => assert!(!service.restore()?),
            "unreadable" => assert!(service.restore().is_err()),
            "enabled" | "manual" | "receiver" => assert!(service.restore()?),
            _ => panic!("unexpected service test case"),
        }
        Ok(())
    }

    #[test]
    fn service_pause_needs_an_unambiguous_systemd_state() -> io::Result<()> {
        assert_eq!(
            Unit::parse("MainPID=427\nActiveState=active\n")?,
            Unit::Active(427)
        );
        assert_eq!(
            Unit::parse("ActiveState=inactive\nMainPID=0")?,
            Unit::Inactive
        );
        assert_eq!(
            Unit::parse("ActiveState=deactivating\nMainPID=0")?,
            Unit::Stopping
        );
        for invalid in [
            "",
            "ActiveState=active",
            "ActiveState=active\nMainPID=0",
            "ActiveState=activating\nMainPID=37",
            "ActiveState=inactive\nMainPID=37",
        ] {
            assert!(Unit::parse(invalid).is_err());
        }
        Ok(())
    }

    fn generic() -> (Selection, Config) {
        let mut fixture = simulated();
        fixture.report["driver"] = "generic".into();
        let caps = fixture.selection();
        let config = Config::select(caps, Goal::Saved, Baseline, true, false, 36, true).unwrap();
        (caps, config)
    }

    #[test]
    fn dedicated_trials_keep_station_down_while_comparing_rates_and_reconnecting() {
        let (caps, shared) = generic();
        let base = Config {
            shared: false,
            ..shared
        };
        let mut attempts = Attempts::new(base, Some(1), true);
        assert_eq!(attempts.next(), Some((Baseline, base)));
        let mut a = Assessment::new(Goal::Saved, Baseline, 0);
        a.config = Some(base);
        a.radio = true;
        a.observe(
            1,
            &Evidence::Step {
                step: Step::Association,
            },
        );
        // Silence alone cannot select a rate or lower a station.
        assert!(a.comparisons(End::Timeout, caps).is_empty());
        a.observe(
            2,
            &Evidence::Enrollment {
                state: Milestone::AssociationReply,
                errno: None,
            },
        );
        assert_eq!(
            a.comparisons(End::Timeout, caps),
            [StationDown, OtherRole, OtherBand]
        );
        attempts.compare(&a, End::Timeout, caps);
        let down = Config { up: false, ..base };
        assert_eq!(attempts.next(), Some((StationDown, down)));
        a.config = Some(down);
        a.observe(3, &Evidence::Step { step: Step::Hello });
        attempts.compare(&a, End::Timeout, caps);
        let driver = Config {
            driver_rate: true,
            ..down
        };
        assert_eq!(attempts.next(), Some((DriverRate, driver)));
        a.config = Some(driver);
        for step in [
            Step::Encryption,
            Step::Confirmed,
            Step::ProtectedMetadata,
            Step::Input,
        ] {
            a.observe(4, &Evidence::Step { step });
        }
        a.reports = 8;
        let first = observation(&a, [2; 6]).unwrap();
        assert!(first.profile.down && first.profile.tx == adaptive::Tx::DriverRate);
        attempts.reconnect(DriverRate, driver);
        assert_eq!(attempts.next(), Some((DriverRate, driver)));
        assert!(attempts.next().is_none());
        a.goal = Goal::Reconnect;
        assert_eq!(observation(&a, [2; 6]).unwrap().profile, first.profile);
    }

    #[test]
    fn a_dedicated_beacon_refusal_excludes_only_that_radio_and_rechecks_band_support() {
        let (mut caps, shared) = generic();
        caps.monitor_retry[0] = false;
        caps.temporary_station[0] = false;
        let base = Config {
            shared: false,
            ..shared
        };
        let mut attempts = Attempts::new(base, Some(1), true);
        attempts.next();
        let mut a = Assessment::new(Goal::Pair, Baseline, 0);
        a.config = Some(base);
        a.stage = Step::StartAp;
        attempts.compare(&a, End::Error, caps);
        let (variant, other) = attempts.next().unwrap();
        assert_eq!(variant, OtherBand);
        assert_eq!(other.channel, 1);
        assert_eq!(other.pairing(), pairing::Support::ApOnly);
        assert!(attempts.queue.iter().any(|(_, c)| !c.up && c.channel == 36));
        assert!(
            attempts
                .queue
                .iter()
                .all(|(_, c)| c.radio() != base.radio())
        );
    }

    #[test]
    fn comparisons_keep_the_role_that_reached_hello_and_repeat_it_on_reconnect() {
        let (caps, base) = generic();
        let mut attempts = Attempts::new(base, None, true);
        assert_eq!(attempts.next(), Some((Baseline, base)));
        let mut a = Assessment::new(Goal::Saved, Baseline, 0);
        a.config = Some(base);
        a.stage = Step::StartAp;
        attempts.compare(&a, End::Error, caps);
        let go = Config { go: true, ..base };
        assert_eq!(attempts.next(), Some((OtherRole, go)));
        a.config = Some(go);
        a.radio = true;
        a.associations = 1;
        a.hello = true;
        attempts.compare(&a, End::Timeout, caps);
        let driver = Config {
            driver_rate: true,
            ..go
        };
        assert_eq!(attempts.next(), Some((DriverRate, driver)));
        // A worse attempt cannot replace the role or enqueue more changes.
        a.config = Some(driver);
        a.observe(
            1,
            &Evidence::Step {
                step: Step::Association,
            },
        );
        a.observe(2_000_001, &Evidence::Polls { count: 240 });
        attempts.compare(&a, End::Timeout, caps);
        let queued = Config {
            driver_uapsd: true,
            ..driver
        };
        assert_eq!(attempts.next(), Some((DriverUapsd, queued)));
        assert!(attempts.next().is_none());
        attempts.reconnect(DriverUapsd, queued);
        assert_eq!(attempts.next(), Some((DriverUapsd, queued)));
        assert!(attempts.next().is_none());
    }

    #[test]
    fn rejected_role_stays_excluded_after_rate_changes_and_reconnect() {
        let (caps, base) = generic();
        for denied in [Step::StartAp, Step::Association] {
            let mut attempts = Attempts::new(base, None, true);
            attempts.next();
            let mut a = Assessment::new(Goal::Saved, Baseline, 0);
            a.config = Some(base);
            a.observe(1, &Evidence::Step { step: denied });
            if denied == Step::Association {
                a.radio = true;
                a.observe(
                    2,
                    &Evidence::SendError {
                        route: Route::Ap,
                        subtype: 0x10,
                        errno: Some(nix::libc::EINVAL),
                        timed_out: false,
                    },
                );
            }
            attempts.compare(&a, End::Error, caps);
            let (variant, go) = attempts.next().unwrap();
            assert_eq!(variant, OtherRole);
            assert!(go.go);
            for goal in [Goal::Saved, Goal::Reconnect] {
                if goal == Goal::Reconnect {
                    attempts.reconnect(variant, go);
                    assert_eq!(attempts.next(), Some((variant, go)));
                }
                let mut a = Assessment::new(goal, variant, 0);
                a.config = Some(go);
                a.radio = true;
                a.associations = 1;
                a.hello = true;
                attempts.compare(&a, End::Timeout, caps);
                let mut count = 0;
                while let Some((_, config)) = attempts.next() {
                    assert!(config.go, "revisited {denied:?} refusal on {goal:?}");
                    count += 1;
                    a.config = Some(config);
                    attempts.compare(&a, End::Timeout, caps);
                }
                assert_eq!(count, 2);
            }
        }
    }

    #[test]
    fn a_rate_comparison_needs_sustained_live_polls_on_the_same_association() {
        let (caps, base) = generic();
        let mut a = Assessment::new(Goal::Saved, Baseline, 0);
        a.config = Some(base);
        a.radio = true;
        let association = Evidence::Step {
            step: Step::Association,
        };
        a.observe(1, &association);
        a.observe(100_001, &Evidence::Polls { count: 128 });
        assert!(a.comparisons(End::Timeout, caps).is_empty());
        a.observe(2_000_001, &Evidence::Polls { count: 128 });
        assert!(a.comparisons(End::Timeout, caps).is_empty());
        a.observe(3_000_000, &Evidence::Polls { count: 236 });
        assert_eq!(
            a.comparisons(End::Timeout, caps),
            [DriverRate, DriverUapsd, OtherRole]
        );
        a.observe(3_000_001, &association);
        a.observe(6_000_001, &Evidence::Removed { polls: 300 });
        assert!(a.comparisons(End::Timeout, caps).is_empty());
    }

    #[test]
    fn only_a_definite_association_refusal_can_compare_roles_on_a_send_error() {
        let (caps, base) = generic();
        for errno in [nix::libc::EINVAL, nix::libc::EOPNOTSUPP] {
            let mut a = Assessment::new(Goal::Saved, Baseline, 0);
            a.config = Some(base);
            a.radio = true;
            a.observe(
                1,
                &Evidence::Step {
                    step: Step::Association,
                },
            );
            let error = io::Error::from_raw_os_error(errno);
            assert!(!a.retryable_error(&error));
            a.observe(
                2,
                &Evidence::SendError {
                    route: Route::Ap,
                    subtype: 0x10,
                    errno: Some(errno),
                    timed_out: false,
                },
            );
            assert!(a.retryable_error(&error));
            assert!(!a.retryable_error(&io::Error::from_raw_os_error(nix::libc::EIO)));
            assert_eq!(a.comparisons(End::Error, caps), [OtherRole]);
        }
    }

    #[test]
    fn no_signal_ambiguous_delivery_and_authentication_do_not_start_another_radio() {
        let (caps, base) = generic();
        for i in 0..5 {
            let mut attempts = Attempts::new(base, None, true);
            attempts.next();
            let mut a = Assessment::new(Goal::Pair, Baseline, 0);
            a.config = Some(base);
            a.radio = true;
            if i > 0 {
                a.request = true;
                a.observe(
                    1,
                    &Evidence::Submitted {
                        route: Route::Ap,
                        accepted: i != 4,
                    },
                );
            }
            if i == 2 {
                a.associations = 1;
                a.observe(
                    2,
                    &Evidence::Step {
                        step: Step::Authentication,
                    },
                );
            }
            if i == 3 {
                a.associations = 1;
                a.observe(
                    2,
                    &Evidence::SendError {
                        route: Route::Ap,
                        subtype: 0x10,
                        errno: None,
                        timed_out: true,
                    },
                );
            }
            attempts.compare(&a, End::Timeout, caps);
            assert!(attempts.next().is_none());
        }
    }

    #[test]
    fn comparisons_deduplicate_complete_configs_and_stop_at_six() {
        let (caps, base) = generic();
        let mut attempts = Attempts::new(base, None, true);
        let mut seen = Vec::new();
        while let Some((variant, config)) = attempts.next() {
            assert!(!seen.contains(&config));
            seen.push(config);
            let mut a = Assessment::new(Goal::Pair, variant, 0);
            a.config = Some(config);
            a.radio = true;
            a.request = true;
            a.observe(
                1,
                &Evidence::Submitted {
                    route: if config.monitor_first {
                        Route::Monitor
                    } else {
                        Route::Ap
                    },
                    accepted: true,
                },
            );
            a.observe(
                2,
                &Evidence::Status {
                    reply: ReplyKind::Pairing,
                    ack: false,
                    netlink: false,
                    rate_500kbps: None,
                    retries: None,
                },
            );
            attempts.compare(&a, End::Timeout, caps);
        }
        assert_eq!(seen.len(), 6);
        assert!(seen.iter().any(|p| p.go && p.monitor_first));
    }

    #[test]
    fn a_guided_pairing_route_needs_one_acknowledged_reply_and_verified_pairing() {
        for (route, expected) in [
            (Route::Ap, adaptive::Reply::Ap),
            (Route::Monitor, adaptive::Reply::Monitor),
            (Route::TemporaryStation, adaptive::Reply::Prepared),
        ] {
            let mut trace = enrollment::Trace::default();
            let reply = Evidence::Submitted {
                route,
                accepted: true,
            };
            trace.observe(1, &reply);
            trace.observe(
                2,
                &Evidence::Status {
                    reply: ReplyKind::Pairing,
                    ack: true,
                    netlink: true,
                    rate_500kbps: None,
                    retries: None,
                },
            );
            assert_eq!(trace.confirmed_reply(), None);
            for state in [Milestone::Saved, Milestone::Verified] {
                trace.observe(3, &Evidence::Enrollment { state, errno: None });
            }
            assert_eq!(trace.confirmed_reply(), Some(expected));
            trace.observe(4, &reply);
            assert_eq!(trace.confirmed_reply(), None);
        }
    }

    #[test]
    fn a_guided_hint_requires_both_encrypted_input_and_station_reception() {
        let (_, config) = generic();
        let mut a = Assessment::new(Goal::Saved, DriverRate, 0);
        a.config = Some(Config {
            driver_rate: true,
            go: true,
            ..config
        });
        let peer = [2; 6];
        for step in [
            Step::Beacon,
            Step::Association,
            Step::Hello,
            Step::Encryption,
            Step::Confirmed,
            Step::ProtectedMetadata,
            Step::Input,
        ] {
            a.observe(2, &Evidence::Step { step });
        }
        a.reports = 5;
        assert!(observation(&a, peer).is_none());
        a.observe(
            4,
            &Evidence::Link {
                station_rx: 7,
                carrier_changes: 0,
            },
        );
        let hint = observation(&a, peer).unwrap();
        assert_eq!(hint.profile.tx, adaptive::Tx::DriverRate);
        assert!(hint.profile.go && !hint.reply_confirmed);
        a.reports = 0;
        assert!(observation(&a, peer).is_none());
        a.reports = 5;
        a.observe(
            5,
            &Evidence::Link {
                station_rx: 7,
                carrier_changes: 1,
            },
        );
        assert!(observation(&a, peer).is_none());
    }
}
