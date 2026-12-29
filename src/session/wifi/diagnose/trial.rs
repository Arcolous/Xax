// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Exercise the production packet loop and normal controller verification.
//! Each reconnect starts with a fresh socket, empty session and closed beacon.
use super::*;
use crate::session::GamepadAction;
use serde_json::json;

// The station is disconnected on a receiver. Measure the temporary AP
// and monitor separately from the packet socket, outside the input loop.
pub(super) const STATS: [&str; 6] = [
    "rx_packets",
    "tx_packets",
    "rx_errors",
    "tx_errors",
    "rx_dropped",
    "tx_dropped",
];

fn stats(path: &Path, index: u32) -> [Option<u64>; STATS.len()] {
    let values = STATS.map(|field| {
        std::fs::read_to_string(path.join("statistics").join(field))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    });
    if interface::index(path).ok() == Some(index) {
        values
    } else {
        [None; STATS.len()]
    }
}

pub(super) struct Trial<'a> {
    pub goal: Goal,
    pub target: &'a mut Option<Mac>,
    pub motors: &'a mut bool,
    pub stop: &'a AtomicBool,
    pub log: &'a mut Log,
    pub server: &'a mut status::Server,
    pub shared: &'a mut Option<roam::SharedConnection>,
    pub name: &'a str,
    pub port: &'a str,
}

impl Trial<'_> {
    fn role(&self) -> Role<'static> {
        if self.port.starts_with("wifi:") {
            Role::Supplement
        } else {
            Role::Receiver(None, None)
        }
    }
    pub fn run(&mut self, radio: &mut Wifi<socket::Socket>, bonds: Bonds) -> io::Result<End> {
        radio.target = *self.target;
        radio.diagnostic = true;
        let channels = radio.io.interfaces.channels.clone();
        let links = radio.io.interfaces.diagnostic_links().map(|(name, index)| {
            let path = Path::new("/sys/class/net").join(name);
            let initial = stats(&path, index);
            (path, index, initial)
        });
        let result = if self.goal == Goal::Radio {
            let mut done = false;
            channels
                .guard(self.role(), None, self.shared, |guard| {
                    for _ in 0..10 {
                        if self.stop.load(Ordering::Relaxed)
                            || guard.ended()
                            || Path::new(power::SLEEP).is_dir()
                        {
                            return Ok(());
                        }
                        std::thread::sleep(power::POLL);
                    }
                    radio.io.interfaces.check()?;
                    done = true;
                    Ok(())
                })
                .map(|()| if done { End::Done } else { End::Interrupted })
        } else {
            self.controller(radio, bonds)
        };
        *self.target = radio.target;
        for peer in radio.peers.values_mut() {
            peer.finish_setup(false);
        }
        let mut counters = radio.io.diagnostic_timing();
        for (label, (path, index, before)) in ["ap", "monitor"].into_iter().zip(links) {
            let after = stats(&path, index);
            for (i, field) in STATS.iter().enumerate() {
                let delta = before[i].zip(after[i]).and_then(|(a, b)| b.checked_sub(a));
                counters["interfaces"][label][*field] = json!(delta);
            }
        }
        ui::transport(&counters, false);
        self.log.add(Evidence::Transport { counters })?;
        result
    }

    fn controller(&mut self, radio: &mut Wifi<socket::Socket>, bonds: Bonds) -> io::Result<End> {
        let channels = radio.io.interfaces.channels.clone();
        let start = Instant::now();
        let mut session = Session::new(radio, false, start, bonds);
        session.read_only = self.goal != Goal::Pair;
        session.pair.close();
        if self.goal == Goal::Pair {
            step(Step::Pairing);
            session.start_pairing(start)?;
        }
        let mut guidance = Guidance::default();
        // Keep the normal desktop and CLI approval paths available during
        // first use, without exposing unrelated commands during the trial.
        let mut approvals = (self.goal == Goal::Pair)
            .then(|| control_socket::Server::new(control_socket::adapter(self.port)?))
            .transpose()?;
        let mut end = End::Interrupted;
        let mut progress = Progress::new(self.goal, start);
        let shared = session.r.shared;
        let expected = if shared {
            interface::Link::Connected
        } else {
            interface::Link::Disconnected
        };
        let mut link_at = start;
        let station = Path::new("/sys/class/net").join(self.name);
        let link = interface::connection(&station)?;
        let rx = || {
            std::fs::read_to_string(station.join("statistics/rx_packets"))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        let first_rx = rx();
        let result = channels.guard(self.role(), None, self.shared, |guard| {
            session.listen(self.stop, guard, None, self.server, |s, now| {
                self.log.flush()?;
                if let Some(control) = &mut approvals
                    && let Some((peer, request)) = control.poll(now)?
                {
                    if matches!(request.split_once(' '), Some(("approve" | "deny", _))) {
                        s.adapter_command(&request, now, peer)?;
                    } else {
                        control_socket::reply(
                            peer,
                            Err(io::Error::other("Wi-Fi diagnostics are running")),
                        );
                    }
                }
                if now >= link_at {
                    link_at = now + Duration::from_secs(1);
                    let live = interface::connection(&station)?;
                    if let Some((before, after)) = first_rx.zip(rx()) {
                        self.log.add(Evidence::Link {
                            station_rx: after.saturating_sub(before),
                            carrier_changes: live.1.saturating_sub(link.1),
                        })?;
                    }
                    if live != link
                        || shared != s.r.shared
                        || interface::link(&station)? != expected
                    {
                        return Err(station_changed());
                    }
                }
                guidance.show(s, &progress, now, self.port);
                if let Some(reason) = progress.observe(s, now, self.motors) {
                    end = reason;
                    return Ok(true);
                }
                Ok(false)
            })
        });
        session.r.stopping = true;
        for (&id, client) in &mut session.clients.0 {
            client.stop_outputs(id, session.r);
        }
        result?;
        Ok(end)
    }
}

// Changes to the requested action take priority over the reminder interval.
#[derive(Clone, Copy, PartialEq)]
enum Prompt {
    Sync,
    Restart,
    Resync,
    Connect,
    Reconnect,
    Approval,
    Verify,
    FirstInput,
    Response,
}

#[derive(Default)]
struct Guidance {
    last: Option<(Prompt, Instant)>,
}

impl Guidance {
    fn due(&mut self, prompt: Prompt, now: Instant) -> bool {
        if self.last.is_some_and(|(prev, at)| {
            prev == prompt && now.saturating_duration_since(at) < Duration::from_secs(15)
        }) {
            return false;
        }
        self.last = Some((prompt, now));
        true
    }

    fn show<T: Air>(
        &mut self,
        session: &Session<Wifi<T>>,
        progress: &Progress,
        now: Instant,
        name: &str,
    ) {
        use Prompt::*;
        if progress.input.is_some() || now >= progress.deadline {
            return;
        }
        let (action, seconds) = session.pair.retry(now).unzip();
        let prompt = if matches!(
            session.pair.feedback,
            Some(status::PairingFeedback::AwaitingApproval)
        ) {
            Approval
        } else if let Some(action) = action {
            match action {
                status::RetryAction::Restart => Restart,
                status::RetryAction::Resync => Resync,
            }
        } else if session
            .clients
            .0
            .values()
            .any(|client| client.gamepad_ready() && !client.input_ready())
        {
            FirstInput
        } else if !session.clients.0.is_empty() {
            Verify
        } else if session.pair.candidate.is_some() {
            Response
        } else if session.pair.accepts(now) {
            Sync
        } else if progress.goal == Goal::Reconnect {
            Reconnect
        } else if progress.goal == Goal::Saved {
            Connect
        } else {
            return;
        };
        if !self.due(prompt, now) {
            return;
        }
        match prompt {
            Sync => ui::action(
                "Pair one controller",
                "1. Turn on just the controller you want to pair.\n2. Hold the sync button until the light flashes rapidly.",
            ),
            Resync => ui::action(
                "Hold sync again on the SAME controller",
                &format!(
                    "Setup did not start. Turn the controller on if needed.\nHold sync until the light flashes rapidly. {} seconds left.",
                    seconds.unwrap_or_default()
                ),
            ),
            Restart => ui::action(
                "Restart the SAME controller now",
                &format!(
                    "1. Turn it off and back on.\n2. Hold sync again until the light flashes rapidly.\n   {} seconds left.",
                    seconds.unwrap_or_default()
                ),
            ),
            Connect => ui::action(
                "Turn on one saved controller",
                "Do not press sync. Keep the other controllers off.",
            ),
            Reconnect => ui::action(
                "Reconnect the same controller",
                "Turn it back on if needed. Do not press sync.",
            ),
            Approval => ui::action(
                "Review the device approval request",
                &format!(
                    "Use the desktop prompt or the command above in another\nterminal. Add --port {name} to the command."
                ),
            ),
            Verify => println!("  Checking the controller. Leave it on and keep the sticks still."),
            FirstInput => ui::action(
                "Move a stick now",
                "Connected. Checking encrypted input for this diagnostic.",
            ),
            Response => println!("  Sync received. Waiting for the controller to connect."),
        }
    }
}

// Keep prompts, timers and sampling testable with the simulated transport.
pub(super) struct Progress {
    goal: Goal,
    deadline: Instant,
    input: Option<(Instant, Instant)>,
    verifying: bool,
    approval: bool,
    sample_at: Instant,
    attempted: bool,
    exercise: Option<exercise::Exercise>,
    sweep: Option<calibration::Sweep>,
}

impl Progress {
    pub fn new(goal: Goal, start: Instant) -> Self {
        let wait = match goal {
            Goal::Pair => 60,
            Goal::Reconnect => 45,
            _ => 35,
        };
        Self {
            goal,
            deadline: start + Duration::from_secs(wait),
            input: None,
            verifying: false,
            approval: false,
            sample_at: start,
            attempted: false,
            exercise: None,
            sweep: None,
        }
    }
    pub fn observe<T: Air>(
        &mut self,
        s: &mut Session<Wifi<T>>,
        now: Instant,
        motors: &mut bool,
    ) -> Option<End> {
        if self.goal == Goal::Pair {
            use crate::status::PairingFeedback::*;
            match s.pair.feedback {
                Some(Denied) => return Some(End::Approval),
                Some(Cancelled) => return Some(End::Interrupted),
                Some(Failed | TimedOut) if self.approval => return Some(End::Approval),
                Some(Failed | TimedOut) => return Some(End::Timeout),
                _ => (),
            }
        }
        if !self.verifying && (s.pair.candidate.is_some() || !s.clients.0.is_empty()) {
            self.verifying = true;
            self.deadline = now + Duration::from_secs(60);
        }
        if now >= self.deadline && self.exercise.is_none() {
            return Some(if self.approval {
                End::Approval
            } else {
                End::Timeout
            });
        }
        let Some((&slot, client)) = s.clients.0.first_key_value() else {
            return self.input.map(|_| End::Disconnected);
        };
        self.approval = client.approval.is_some();
        let due = now >= self.sample_at;
        if due {
            if let Some(peer) = s.r.peers.get(&slot) {
                mark(Evidence::Polls { count: peer.polls });
            }
            self.sample_at = now + Duration::from_secs(1);
        }
        if !client.input_ready()
            || self.goal == Goal::Pair && s.pair.last_paired != Some(client.mac)
            || client.retirement().is_some()
            || !s.bonds.paired().contains_key(&client.mac)
        {
            return self.input.map(|_| End::Disconnected);
        }
        let first_sample = self.input.is_none();
        let (first, associated) = *self.input.get_or_insert((now, client.associated));
        if associated != client.associated {
            return Some(End::Disconnected);
        }
        let elapsed = now.saturating_duration_since(first);
        let reconnect = self.goal == Goal::Reconnect;
        let measure =
            s.r.calibrate && (!reconnect || s.r.trial_play != calibration::Play::default());
        if first_sample {
            if measure && reconnect {
                ui::action(
                    "Move both sticks for 4 seconds",
                    "Checking the chosen timing on a fresh connection.",
                );
            } else if measure {
                ui::action(
                    "Move both sticks for up to 32 seconds",
                    "Keep moving until the comparison ends. Tap a few buttons and feel for the motor pulses.",
                );
            } else {
                self.exercise = Some(exercise::Exercise::default());
                ui::action(
                    "Move both sticks until prompted to stop",
                    "Keep circling the sticks for at least 12 seconds. You can also tap buttons.",
                );
            }
            self.deadline = now + Duration::from_secs(if measure { 40 } else { 20 });
        }
        let measuring = measure && (elapsed >= Duration::from_secs(12) || reconnect);
        let done = self.exercise.as_mut().is_some_and(|exercise| {
            now >= self.deadline
                || client.endpoints[&0].pad.as_ref().is_some_and(|pad| {
                    exercise.observe(now, client.rx_stats.report_count(), pad, &mut self.deadline)
                })
        });
        if due
            || first_sample
            || done
            || (measuring && self.sweep.as_ref().is_none_or(|s| s.due(now)))
        {
            let wireless = client.wireless(now);
            let active = client
                .endpoints
                .get(&0)
                .and_then(|ep| ep.pad.as_ref())
                .and_then(|pad| pad.last_activity())
                .is_some_and(|t| {
                    t >= first && now.saturating_duration_since(t) < Duration::from_secs(2)
                });
            mark(Evidence::Sample {
                reports: wireless.input_reports,
                active,
                signal_dbm: client.rx_stats.dbm(),
                max_gap_us: wireless.max_report_interval_us,
                timing: json!({"polling":wireless.wifi_polling,"driver_delay":wireless.driver_delay,"last_report_ms":wireless.last_report_ms_ago}),
            });
            self.sample_at = now + Duration::from_secs(1);
            if measuring {
                use calibration::{Meter, Next, Play, Sweep};
                // Keep all comparisons on one verified, active host-managed link.
                if s.r.peers.len() != 1 {
                    return Some(End::Interrupted);
                }
                let rate = s.r.io.policy().driver_rate;
                let peer = s.r.peers.get_mut(&slot)?;
                if peer.setup || peer.delivery != ControllerDelivery::HostManaged {
                    return None;
                }
                if reconnect && self.sweep.is_none() {
                    peer.play = s.r.trial_play;
                }
                let reports = wireless.input_reports;
                let sweep = self
                    .sweep
                    .get_or_insert_with(|| Sweep::new(now, reports, rate, reconnect));
                if let Some(meter) = &mut peer.meter {
                    meter.motion(active, wireless.driver_delay.map(|delay| delay.max_us));
                    if !sweep.due(now) {
                        return None;
                    }
                    let sample = peer
                        .meter
                        .take()?
                        .finish(peer.play, reports.saturating_sub(sweep.reports));
                    let next = sweep.advance(sample);
                    let selected = next == Next::Verified;
                    mark(Evidence::Pacing { sample, selected });
                    ui::pacing(&sample, selected);
                    match next {
                        Next::Verified => return Some(End::Done),
                        Next::Default => {
                            peer.play = Play::default();
                            println!(
                                "  No repeatable timing improvement. Keeping the default timing."
                            );
                            return Some(End::Done);
                        }
                        Next::Measure(play) => peer.play = play,
                    }
                }
                sweep.reports = reports;
                sweep.start = now;
                peer.meter = Some(Meter::new());
                peer.next_empty = Some(now);
                return None;
            }
        }
        if self.goal != Goal::Reconnect
            && !*motors
            && !self.attempted
            && elapsed >= Duration::from_secs(4)
        {
            self.attempted = true;
            match s.gamepad_action(&slot.to_string(), GamepadAction::TestRumble, now) {
                Ok(_) => {
                    ui::action(
                        "Check the motor pulses",
                        "Keep moving the sticks. Feel for this order.\nLeft grip -> Right grip -> Left trigger -> Right trigger",
                    );
                    *motors = true;
                }
                Err(e) => {
                    println!("Skipping feedback. {e}");
                    for step in [Step::Rumble, Step::Triggers] {
                        mark(Evidence::Check {
                            step,
                            grade: Grade::Skipped,
                            reason: Reason::Unavailable,
                            errno: e.raw_os_error(),
                        });
                    }
                }
            }
        }
        done.then_some(End::Done)
    }
}

#[test]
fn urgent_prompts_replace_wait_messages_and_reminders_are_spaced_out() {
    let mut guide = Guidance::default();
    let start = Instant::now();
    assert!(guide.due(Prompt::Sync, start));
    assert!(!guide.due(Prompt::Sync, start + Duration::from_secs(1)));
    assert!(guide.due(Prompt::Response, start + Duration::from_secs(2)));
    assert!(guide.due(Prompt::Restart, start + Duration::from_secs(2)));
    assert!(!guide.due(Prompt::Restart, start + Duration::from_secs(16)));
    assert!(guide.due(Prompt::Restart, start + Duration::from_secs(17)));
    assert!(guide.due(Prompt::Resync, start + Duration::from_secs(17)));
    assert!(!guide.due(Prompt::Resync, start + Duration::from_secs(18)));
    assert!(guide.due(Prompt::Verify, start + Duration::from_secs(18)));
    assert!(guide.due(Prompt::Approval, start + Duration::from_secs(18)));
}
