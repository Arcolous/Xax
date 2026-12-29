// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Short, scrollback-friendly instructions. Everything important is also
//! legible on terminals without colour and when replay is piped to a file.
use super::{evidence::*, *};

const LINE: &str = "----------------------------------------------------";

// Keep the original schema labels for saved reports. In the event stream
// these are host actions, distinct from the scored encryption check.
impl Step {
    pub(super) fn milestone(self) -> String {
        match self {
            Self::Encryption => "Link key installed".into(),
            Self::Confirmed => "Encryption reply submitted".into(),
            Self::ProtectedMetadata => "Protected metadata verified".into(),
            Self::ProtectedCapabilities => "Protected gamepad capabilities verified".into(),
            Self::Motion => "Sustained input".into(),
            Self::Idle => "Rest after release".into(),
            Self::Resume => "Input and release after rest".into(),
            _ => format!("{self:?}"),
        }
    }
}

impl Reason {
    pub(super) fn failure_label(self) -> String {
        match self {
            Self::Unresponsive => "No accepted poll or fresh protected data for 2 s".into(),
            Self::NoActiveStatus => "Active status timed out before authentication".into(),
            Self::CapabilitiesTimeout => "Protected gamepad capabilities timed out".into(),
            Self::CapabilitiesRejected => "Controller returned a Get Capabilities error".into(),
            _ => format!("{self:?}"),
        }
    }
}

fn title(text: &str) -> String {
    if io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").is_ok_and(|term| term != "dumb")
    {
        format!("\x1b[1;36m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn section(text: &str) {
    println!("\n{}\n{LINE}", title(text));
}

pub fn action(instruction: &str, details: &str) {
    println!(
        "\n{LINE}\n{}\n{details}\n{LINE}",
        title(&format!(">>> {instruction}"))
    );
}

pub fn prompt(question: &str) {
    print!("\n{}\n> ", title(&format!(">>> {question}")));
}

pub fn goal_name(goal: Goal) -> &'static str {
    match goal {
        Goal::Radio => "Radio setup",
        Goal::Pair => "Pair a controller",
        Goal::Saved => "Connect a saved controller",
        Goal::Reconnect => "Reconnect with pairing closed",
    }
}

pub fn trial(number: u16, goal: Goal, variant: Variant) {
    let test = goal_name(goal);
    let setting = match variant {
        Variant::Baseline => "Default settings",
        Variant::OtherRole => "Alternate radio role",
        Variant::StationDown => "Idle station down",
        Variant::DriverRate => "Driver-selected rate",
        Variant::DriverUapsd => "Driver-managed replies",
        Variant::HostDelivery => "Host replies, driver-selected rate",
        Variant::FixedRate => "Host replies, fixed rate",
        Variant::EarlyStation => "Prepare a temporary station at sync",
        Variant::DeferredStation => "Skip temporary station setup at sync",
        Variant::MonitorFirst => "Send the first reply through the monitor",
        Variant::ApOnly => "Access point replies only",
        Variant::NoStation => "No temporary station",
        Variant::OtherBand => "Alternate frequency band",
    };
    section(&format!("Trial {number}  |  {test}"));
    println!("  {setting}");
}

pub fn profile(p: adaptive::Profile) {
    let role = if p.go { "P2P-GO" } else { "AP" };
    let station = if p.down { "down" } else { "up" };
    let delivery = match p.tx {
        adaptive::Tx::Fixed => "host replies with requested rates",
        adaptive::Tx::DriverRate => "host replies with driver-selected rates",
        adaptive::Tx::Uapsd => "driver-managed U-APSD",
    };
    println!(
        "  {role} on channel {} with station {station}, {delivery}",
        p.channel
    );
    if p.tx != adaptive::Tx::Uapsd {
        println!(
            "  During play, {} ms between empty replies, {}.",
            p.play.interval().as_millis(),
            play_rate(p.play)
        );
    }
}

fn play_rate(play: calibration::Play) -> &'static str {
    match play.driver_rate {
        None => "same rate policy as setup",
        Some(true) => "driver-selected rate",
        Some(false) => "fixed rate",
    }
}

pub fn pacing(sample: &calibration::Sample, selected: bool) {
    let result = if selected {
        "  verified"
    } else if !sample.usable() {
        "  inconclusive"
    } else {
        ""
    };
    let status = if sample.ack == 0 && sample.missed == 0 {
        "ACK status unavailable".to_string()
    } else {
        format!("{} missed ACKs, {} acknowledged", sample.missed, sample.ack)
    };
    println!(
        "  {} ms, {}. Wake p95 {} µs, max {} µs. {status}.{result}",
        sample.play.interval().as_millis(),
        play_rate(sample.play),
        sample.p95_us,
        sample.max_us
    );
}

pub fn settings(config: &Config) {
    let role = if config.go { "P2P-GO" } else { "AP" };
    let delivery = if config.driver_uapsd {
        "Driver"
    } else {
        "Host"
    };
    let rates = if config.driver_rate {
        "driver-selected rates"
    } else {
        "fixed rates"
    };
    println!(
        "  Channel {}  |  {role}  |  {delivery} replies, {rates}",
        config.channel
    );
}

pub fn check(step: Step, grade: Grade, reason: Reason) {
    match (step, grade, reason) {
        (Step::Beacon, _, Reason::Blocked) => println!("  Radio blocked. Check the Wi-Fi switch."),
        (Step::Beacon, _, Reason::ReadOnly) => println!("  Read-only report. No radio changes."),
        (Step::Capabilities, Grade::Fail, _) => {
            println!("  No supported radio configuration found.")
        }
        (Step::Isolation, Grade::Pass, _) => println!("  Shared Wi-Fi checks passed."),
        (Step::Isolation, Grade::Skipped, Reason::Unavailable) => {
            println!("  Gateway checks unavailable. Continuing with radio setup.")
        }
        (Step::Motion, Grade::Inconclusive, _) => {
            println!("  Input received, but no movement detected.")
        }
        (Step::RestoreService, Grade::Pass, _) => println!("  Xax Wi-Fi service restarted."),
        (Step::Rumble | Step::Triggers, _, _) => println!("  {step:?}  {grade:?}"),
        (_, Grade::Fail, _) => println!("  {step:?} failed ({reason:?})."),
        _ => (),
    }
}

pub fn first_reply(a: &Assessment, pairing: &enrollment::Report) {
    if let (Some(route), Some(us)) = (a.enrollment.first_route, pairing.first_reply_us) {
        let route = match route {
            Route::Ap => "AP",
            Route::Monitor => "monitor",
            Route::TemporaryStation => "AP with temporary station",
        };
        println!("  First reply submitted via {route} after {us} µs.");
    }
}

// Reports are untrusted. Print only known labels and numeric values.
pub fn transport(c: &serde_json::Value, verbose: bool) {
    let count = |v: &serde_json::Value| v.as_u64().unwrap_or(0);
    let drops = c["socket_drops"].as_u64();
    if verbose || drops.is_some_and(|v| v != 0) || count(&c["truncated"]) > 0 {
        println!(
            "  Monitor reads {}, truncated {}, socket drops {}",
            count(&c["reads"]),
            count(&c["truncated"]),
            drops.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
        );
    }
    if verbose {
        for role in ["ap", "monitor"] {
            let stats = &c["interfaces"][role];
            for field in trial::STATS {
                if let Some(n) = stats[field].as_u64() {
                    println!("  {role} {field}  {n}");
                }
            }
        }
        if let Some(delay) = c["read_delay_us"]["p95"].as_u64() {
            println!("  Monitor queue delay p95 {delay} µs");
        }
        for (_, label) in Rejection::ALL {
            let n = count(&c["rejected"][label]);
            if n > 0 {
                println!("  Rejected {n}  {label}");
            }
        }
        for label in timing::Timing::transmit_labels() {
            let tx = &c["tx"][label];
            let accepted = count(&tx["accepted"]);
            let rejected = count(&tx["rejected"]);
            let unconfirmed = count(&tx["unconfirmed"]);
            if accepted != 0 || rejected != 0 || unconfirmed != 0 {
                println!(
                    "  {label} submissions  {accepted} accepted, {rejected} rejected, {unconfirmed} unconfirmed"
                );
            }
        }
    }
}

pub fn protected(connected: bool, c: &timing::ProtectedSetup) {
    let status = match c.first_ack {
        Some(true) => "positive",
        Some(false) if c.padded_failure => "negative (four extra zero bytes)",
        Some(false) => "negative",
        None => "unknown",
    };
    println!(
        "  First encryption reply  |  Matched TX status {status}\n  {} polls, {} repeated polls, {} protected submissions ({} Identify, {} metadata ACKs), {} rejected, {} queued\n  {} authenticated frames, {} fresh, {} invalid protected, {} unexpected clear",
        c.polls,
        c.repeated_polls,
        c.submitted,
        c.identify,
        c.metadata_acks,
        c.rejected,
        c.queued,
        c.authenticated,
        c.fresh,
        c.invalid,
        c.clear
    );
    if c.deferred_poll {
        println!("  Elite trial skipped the first eligible poll after reply submission.");
    }
    if let Some(reason) = c.first_rejection {
        println!(
            "  First protected frame rejection  {}",
            reason.description()
        );
    }
    if c.invalid > 1 && (c.zero_packet_numbers > 0 || c.verification_failures > 0) {
        println!(
            "  Of {} rejected, {} had a zero packet number and {} failed CCMP verification.",
            c.invalid, c.zero_packet_numbers, c.verification_failures
        );
    }
    if connected {
        return;
    }
    println!("  {}", protected_finding(c));
}

pub(super) fn protected_finding(c: &timing::ProtectedSetup) -> &'static str {
    if c.fresh > 0 {
        "Fresh protected data reached Xax. Check metadata, transfer progress and input setup."
    } else if c.authenticated > 0 {
        "Protected data authenticated, but none passed the link and replay checks."
    } else if c.invalid > 0 {
        "Protected frames arrived but failed validation."
    } else if c.clear > 0 {
        "Xax saw clear data after submitting the encryption reply. Check the TX report."
    } else if c.polls == 0 && c.repeated_polls > 0 {
        "Only repeated polls reached Xax. They did not open new reply windows."
    } else if c.polls == 0 {
        "Xax recorded no polls or data during protected setup. Check monitor drops and compare an independent capture."
    } else if c.deferred_poll && c.polls == 1 {
        "Only the deferred poll arrived. No further window opened for protected commands."
    } else if c.identify == 0 && c.rejected > 0 {
        "Xax saw polls and rejected writes. Check send errors for Pause and Identify."
    } else if c.identify == 0 {
        "Xax saw polls but did not submit a protected Identify. Check the available reply windows."
    } else {
        "Xax submitted Identify but recorded no protected response."
    }
}

pub fn result(a: &Assessment, end: End, r: &ResultSummary) {
    let verdict = match r.grade {
        Grade::Pass => "PASS",
        Grade::Fail => "FAILED",
        Grade::Inconclusive => "INCONCLUSIVE",
        Grade::Skipped => "SKIPPED",
    };
    println!("  [{verdict}]  {:.1} s", r.elapsed_ms as f64 / 1000.);
    if let Some((connected, counters)) = &a.protected {
        protected(*connected, counters);
    }
    a.timeline.show(false);
    if let Some((advertised, received)) = a.input_size {
        println!(
            "  Rejected a {received}-byte input report. The controller advertised {advertised} bytes."
        );
    }
    if r.grade != Grade::Pass
        && let Some(reason) = r.last_failure
    {
        println!("  Last setup failure  {}", reason.failure_label());
    }
    if let Some(p) = &r.pairing {
        println!("  {}", p.finding.explain());
        first_reply(a, p);
        if p.requests > 0 {
            println!(
                "  Sync requests {}  |  Replies {}  |  ACKs {}  |  Misses {}",
                p.requests, p.submitted, p.acknowledged, p.negative
            );
        }
        if p.saved {
            println!("  Pairing saved.");
        }
    } else if r.grade != Grade::Pass && r.grade != Grade::Skipped {
        println!("  Last stage {} ({end:?})", r.step.milestone());
    }
    if let Some(ms) = r.first_input_ms {
        println!(
            "  First encrypted input {:.1} s after trial start  |  {} reports",
            ms as f64 / 1000.,
            r.reports
        );
        for (step, grade) in &r.checks {
            if matches!(step, Step::Motion | Step::Idle | Step::Resume) {
                println!("  {}  {grade:?}", step.milestone());
            }
        }
    } else if r.associations > 0 {
        println!("  Associations {}  |  Polls {}", r.associations, r.polls);
    }
    if a.unstable {
        println!("  Long gaps between controller updates during activity.");
    }
    if a.enrollment.previously_saved() {
        println!("  The controller was already saved before this test.");
    } else if a.enrollment.new_to_profile() {
        println!("  This controller had no saved entry before sync.");
    }
}

#[derive(Default)]
pub(super) struct Summary {
    pair: bool,
    verified: bool,
    saved: bool,
    reconnect: bool,
    recovered: bool,
}

impl Summary {
    pub fn record(&mut self, a: &Assessment, r: &ResultSummary) {
        self.pair |= a.goal == Goal::Pair;
        self.verified |=
            a.goal == Goal::Pair && a.enrollment.verified() && r.first_input_ms.is_some();
        self.saved |= a.goal == Goal::Saved && r.grade == Grade::Pass;
        self.reconnect |= a.goal == Goal::Reconnect && r.grade == Grade::Pass;
        self.recovered |= a.host_fallback && r.grade == Grade::Pass;
    }

    pub fn print(&self) {
        if !self.pair && !self.saved && !self.reconnect {
            return;
        }
        section("Controller results");
        if self.pair {
            println!(
                "  Pairing           {}",
                if self.verified {
                    "Verified with input"
                } else {
                    "Not verified"
                }
            );
        }
        if self.saved {
            println!("  Saved connection  Passed");
        }
        if self.verified || self.saved || self.reconnect {
            println!(
                "  Reconnect         {}",
                if self.reconnect {
                    "Passed"
                } else {
                    "Not verified"
                }
            );
        }
        if self.recovered {
            println!("  Input worked after switching to host replies.");
        }
    }
}
