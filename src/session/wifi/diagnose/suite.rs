//! One station, profile reservation and optional shared connection for the
//! whole run. Every comparison gets fresh temporary interfaces and session.
use super::*;
use interface::{Link, fixture::Selection};
use std::os::unix::process::CommandExt;

struct Service(Option<String>);
impl Service {
    fn change(unit: &str, action: &str) -> io::Result<()> {
        if !Command::new("systemctl")
            .args([action, unit])
            .process_group(0)
            .status()?
            .success()
        {
            return Err(io::Error::other(format!("could not {action} {unit}")));
        }
        Ok(())
    }
    fn pause(name: &str, port: &str) -> io::Result<Self> {
        let mut guard = Self(None);
        if !Path::new("/run/systemd/system").is_dir() {
            return Ok(guard);
        }
        let unit = toggle::escape(&[toggle::TEMPLATE, name])?;
        let state = Command::new("systemctl")
            .args(["is-active", &unit])
            .output()?;
        if !state.status.success() {
            return Ok(guard);
        }
        if status::read(port)?.busy_for_diagnostics() {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "wait for pairing or recovery to finish and turn off connected controllers before running diagnostics",
            ));
        }
        println!("Pausing the idle Xax Wi-Fi service.");
        Self::change(&unit, "stop")?;
        guard.0 = Some(unit);
        Ok(guard)
    }
    fn restore(&mut self) -> io::Result<()> {
        if let Some(unit) = self.0.take() {
            Self::change(&unit, "start")?;
        }
        Ok(())
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("{e}");
        }
    }
}

// Never lower a connected or managed interface. Don't touch a replacement
// card, even if it has the same name after an unplug.
struct Lowered<'a> {
    name: &'a str,
    parent: u32,
    pending: bool,
}
impl<'a> Lowered<'a> {
    fn start(name: &'a str, parent: u32) -> io::Result<Self> {
        let mut g = Self {
            name,
            parent,
            pending: false,
        };
        if !g.idle()? || !interface::interface_up(&g.path())? {
            return Err(io::ErrorKind::Unsupported.into());
        }
        g.pending = true;
        netlink::set_link(parent, false, None)?;
        if !g.idle()? || interface::interface_up(&g.path())? {
            return Err(station_changed());
        }
        Ok(g)
    }
    fn path(&self) -> PathBuf {
        Path::new("/sys/class/net").join(self.name)
    }
    fn idle(&self) -> io::Result<bool> {
        let path = self.path();
        Ok(nm::device_state(self.name)? == 10
            && interface::link(&path)? == Link::Disconnected
            && interface::index(&path)? == self.parent)
    }
    fn restore(&mut self) -> io::Result<()> {
        if std::mem::take(&mut self.pending) {
            if !self.idle()? {
                return Err(station_changed());
            }
            if !interface::interface_up(&self.path())? {
                netlink::set_link(self.parent, true, None)?;
            }
            if !interface::interface_up(&self.path())? {
                return Err(io::Error::other("could not restore the station up flag"));
            }
        }
        Ok(())
    }
}
impl Drop for Lowered<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!("Station restoration failed. {e}");
        }
    }
}

pub(super) struct Suite<'a> {
    name: &'a str,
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
}

struct Run<'a> {
    profile: Mac,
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
        stop: &'a AtomicBool,
        policy: RadioPolicy,
        tx: hardware::TxCapabilities,
        selected: Selection,
    ) -> io::Result<Self> {
        let path = Path::new("/sys/class/net").join(name);
        Ok(Self {
            name,
            parent: interface::index(&path)?,
            path,
            mode,
            stop,
            policy,
            tx,
            selected,
            target: None,
            motors: false,
            unsafe_restart: false,
        })
    }
    fn validate(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed)
            || Path::new(power::SLEEP).try_exists()?
            || crate::watch::dongle_present(&usb::adapters()?)
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let link = interface::link(&self.path)?;
        if interface::index(&self.path)? != self.parent
            || !matches!(
                (self.mode, link),
                (Mode::Share, Link::Connected) | (Mode::Dedicated(_), Link::Disconnected)
            )
        {
            return Err(station_changed());
        }
        Ok(())
    }
    pub fn run(&mut self, log: &mut Log, goal: Goal) -> io::Result<()> {
        log.checked(Step::Station, self.validate())?;
        let port = format!("wifi:{}", self.name);
        let mut service = log.checked(Step::Service, Service::pause(self.name, &port))?;
        let restore = service.0.is_some();
        log.check(
            Step::Service,
            if restore { Grade::Pass } else { Grade::Skipped },
            Reason::Complete,
        )?;
        let result = self.active(log, &port, goal);
        if result.as_ref().is_err_and(reception_stalled) {
            self.unsafe_restart = true;
        }
        if self.unsafe_restart && service.0.take().is_some() {
            eprintln!("Xax Wi-Fi remains stopped. Check Wi-Fi before restarting the service.");
            log.check(Step::RestoreService, Grade::Skipped, Reason::Stalled)?;
        } else if restore {
            log.checked(Step::RestoreService, service.restore())?;
            log.check(Step::RestoreService, Grade::Pass, Reason::Complete)?;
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
        result
    }

    fn active(&mut self, log: &mut Log, port: &str, mut goal: Goal) -> io::Result<()> {
        self.validate()?;
        let mut server = log.checked(Step::Reservation, status::Server::bind(port))?;
        let pause = if self.mode == Mode::Share {
            if log.checked(
                Step::NetworkManager,
                nm::Sharing::default().next(&self.path, self.name),
            )? != Some(Mode::Share)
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
        if plan.policy != self.policy || plan.tx != self.tx {
            return Err(station_changed());
        }
        let phy = plan.phy;
        let dir = Bonds::state_dir()?;
        let profile = log.checked(Step::Profile, saved::automatic(&dir, plan.mac))?;
        let _identity = log.checked(Step::Reservation, control_socket::reserve(profile))?;
        let bonds = log.checked(Step::Profile, Bonds::open(profile))?;
        log.add(Evidence::Profile {
            empty: bonds.paired().is_empty(),
        })?;
        let _active = power::try_active_lock(&dir, Path::new(power::SLEEP))?
            .ok_or_else(|| io::Error::from(io::ErrorKind::Interrupted))?;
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
            log.error(Step::Inputs, &e)?;
            println!("Controller setup is unavailable. Running radio checks only.");
            goal = Goal::Radio;
        }
        saved::Channel::prepare(
            self.mode,
            Start::Saved,
            &mut plan.scan,
            &bonds,
            plan.mac,
            profile,
        );
        plan.use_saved(profile)?;
        self.validate()?;
        let mut paused = log.checked(
            Step::NetworkManager,
            pause
                .then(|| nm::Pause::start(self.name, self.parent))
                .transpose(),
        )?;
        let mut shared = log.checked(Step::Prepare, plan.prepare_share(self.name))?;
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
                phy,
                baseline: plan.scan[0],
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
        result
    }

    fn trials(
        &mut self,
        log: &mut Log,
        run: &mut Run,
        mut goal: Goal,
        plan: Plan,
    ) -> io::Result<()> {
        let mut first = Some(plan);
        let mut queue = std::collections::VecDeque::from([Variant::Baseline]);
        let mut tried = Vec::new();
        let mut verified = false;
        while let Some(variant) = queue.pop_front() {
            self.validate()?;
            if interface::connection(&self.path)? != run.link {
                return Err(station_changed());
            }
            if tried.contains(&variant) || tried.len() >= 6 {
                continue;
            }
            if !tried.is_empty() {
                println!("  Trying another setting. Stay with the same controller.");
            }
            tried.push(variant);
            log.begin(goal, variant)?;
            let _capture = Capture::start();
            let mut lowered = None;
            let outcome = (|| {
                if variant == Variant::StationDown {
                    if self.mode == Mode::Share {
                        return Ok(End::Ineligible);
                    }
                    lowered = Some(Lowered::start(self.name, self.parent)?);
                }
                let plan = match first.take() {
                    Some(p) => p,
                    None => {
                        let mut p = Plan::inspect(self.name, self.mode, false)?;
                        if p.phy != run.phy
                            || p.policy != self.policy
                            || p.tx != self.tx
                            || !p.scan.contains(&run.baseline)
                        {
                            return Err(station_changed());
                        }
                        p.use_saved(run.profile)?;
                        p
                    }
                };
                self.attempt(log, run, goal, variant, plan)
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
                    } else if e.kind() == io::ErrorKind::Unsupported && variant != Variant::Baseline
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
            if matches!(
                cause,
                End::Interrupted | End::Stalled | End::Changed | End::Approval
            ) {
                return outcome.map(drop);
            }
            if cause == End::Ineligible {
                continue;
            }
            let pass = a.grade(cause) == Grade::Pass;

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
                if pass {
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
            if pass {
                if goal != Goal::Radio && goal != Goal::Reconnect {
                    tried.clear();
                    verified = true;
                    goal = Goal::Reconnect;
                    queue.clear();
                    queue.push_back(variant);
                    continue;
                }
                break;
            }
            if a.last_failure_is_terminal() {
                break;
            }
            for candidate in a.comparisons(cause, self.selected) {
                if !tried.contains(&candidate) && !queue.contains(&candidate) {
                    queue.push_back(candidate);
                }
            }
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
        variant: Variant,
        mut plan: Plan,
    ) -> io::Result<End> {
        use Variant::*;
        let channel = if variant == OtherBand {
            let Some(channel) = plan
                .scan
                .iter()
                .find(|&&ch| pairing::band(ch) != pairing::band(run.baseline))
            else {
                return Ok(End::Ineligible);
            };
            *channel
        } else {
            run.baseline
        };
        plan.scan = vec![channel];
        if variant == OtherRole {
            plan.alternate_role()?;
        }
        let Some(config) = Config::select(
            self.selected,
            goal,
            variant,
            self.mode == Mode::Share,
            plan.is_go(),
            channel,
            interface::interface_up(&self.path)?,
        ) else {
            return Ok(End::Ineligible);
        };
        plan.policy.delivery = if config.driver_uapsd {
            ControllerDelivery::DriverUapsd
        } else {
            ControllerDelivery::HostManaged
        };
        plan.policy.driver_rate = config.driver_rate;
        plan.policy.prepare_first_pairing = config.prepare_first_pairing;
        let mut pairing_support = plan.pairing_support;
        pairing_support[pairing::band(channel)] = config.pairing();
        ui::settings(&config);
        log.add(Evidence::Plan { config })?;
        self.validate()?;
        let bonds = Bonds::open(run.profile)?;
        let interfaces = plan.start()?;
        step(Step::Bind);
        let mut socket = socket::Socket::bind(interfaces, run.profile)?;
        socket.enable_timing(run.profile);
        socket.beacon(false)?;
        socket.interfaces.check()?;
        step(Step::Beacon);
        log.flush()?;
        let mut radio = Wifi::new(run.profile, vec![channel], socket);
        radio.shared = self.mode == Mode::Share;
        radio.pairing_support = pairing_support;
        trial::Trial {
            goal,
            target: &mut self.target,
            motors: &mut self.motors,
            stop: self.stop,
            log,
            server: run.server,
            shared: run.shared,
            name: self.name,
        }
        .run(radio, bonds)
    }
}
