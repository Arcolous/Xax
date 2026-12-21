//! One append-only submission. Completed lines survive an interrupted run.
//! Replay has no access to the live runner, device paths, sockets or profiles.
use super::{evidence::*, *};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
};

const MAX_LINE: usize = 128 * 1024;
const MAX_LOG: u64 = 16 * 1024 * 1024;

pub(super) struct Log {
    out: File,
    start: Instant,
    seq: u64,
    attempt: u16,
    current: Option<Assessment>,
    comparisons: Comparisons,
    summary: ui::Summary,
    length: u64,
}

impl Log {
    pub fn create(path: &Path) -> io::Result<Self> {
        let out = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        if nix::unistd::Uid::effective().is_root()
            && let Some(uid) = std::env::var("SUDO_UID").ok().and_then(|s| s.parse().ok())
        {
            nix::unistd::fchown(&out, Some(nix::unistd::Uid::from_raw(uid)), None)?;
        }
        let mut log = Self {
            out,
            start: Instant::now(),
            seq: 0,
            attempt: 0,
            current: None,
            comparisons: Comparisons::default(),
            summary: ui::Summary::default(),
            length: 0,
        };
        log.add(Evidence::Header {
            schema: SCHEMA,
            xax: env!("CARGO_PKG_VERSION").into(),
            release: !cfg!(debug_assertions),
        })?;
        Ok(log)
    }
    fn us(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.start).as_micros() as u64
    }
    fn write(&mut self, us: u64, data: Evidence) -> io::Result<()> {
        if let Some(a) = &mut self.current {
            a.observe(us, &data);
        }
        let mut line = serde_json::to_vec(&Record {
            seq: self.seq,
            us,
            attempt: self.attempt,
            data,
        })?;
        line.push(b'\n');
        self.length += line.len() as u64;
        if line.len() > MAX_LINE || self.length > MAX_LOG {
            return Err(io::Error::other("diagnostic file size limit reached"));
        }
        self.out.write_all(&line)?;
        self.seq += 1;
        Ok(())
    }
    pub fn flush(&mut self) -> io::Result<()> {
        Capture::drain(|at, point| self.write(self.us(at), point))
    }
    pub fn add(&mut self, data: Evidence) -> io::Result<()> {
        self.flush()?;
        self.write(self.us(Instant::now()), data)
    }
    pub fn check(&mut self, step: Step, grade: Grade, reason: Reason) -> io::Result<()> {
        ui::check(step, grade, reason);
        self.add(Evidence::Check {
            step,
            grade,
            reason,
            errno: None,
        })
    }
    pub fn checked<T>(&mut self, step: Step, result: io::Result<T>) -> io::Result<T> {
        result.inspect_err(|e| {
            let _ = self.error(step, e);
        })
    }
    pub fn error(&mut self, step: Step, e: &io::Error) -> io::Result<()> {
        eprintln!("  {step:?} failed. {e}");
        let reason = if reception_stalled(e) {
            Reason::Stalled
        } else if is_station_change(e) {
            Reason::StationChanged
        } else if e.kind() == io::ErrorKind::Interrupted {
            Reason::Interrupted
        } else {
            match e.kind() {
                io::ErrorKind::PermissionDenied => Reason::PermissionDenied,
                io::ErrorKind::Unsupported => Reason::Unsupported,
                io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => Reason::Invalid,
                io::ErrorKind::NotFound => Reason::Missing,
                io::ErrorKind::AddrInUse | io::ErrorKind::AlreadyExists => Reason::Conflict,
                io::ErrorKind::ResourceBusy => Reason::Busy,
                io::ErrorKind::TimedOut => Reason::Timeout,
                _ => Reason::Error,
            }
        };
        self.add(Evidence::Check {
            step,
            grade: Grade::Fail,
            reason,
            errno: e.raw_os_error(),
        })
    }
    pub fn begin(&mut self, goal: Goal, variant: Variant) -> io::Result<()> {
        self.flush()?;
        self.attempt += 1;
        let us = self.us(Instant::now());
        self.current = Some(Assessment::new(goal, variant, us));
        ui::trial(self.attempt, goal, variant);
        self.write(us, Evidence::Begin { goal, variant })
    }
    pub fn end(&mut self, cause: End) -> io::Result<Assessment> {
        self.flush()?;
        let now = self.us(Instant::now());
        let a = self.current.take().ok_or_else(invalid)?;
        let result = a.result(now, cause);
        let comparison = self.comparisons.compare(self.attempt, &a, &result);
        ui::result(&a, cause, &result);
        self.summary.record(&a, &result);
        self.write(
            now,
            Evidence::End {
                cause,
                result,
                comparison,
            },
        )?;
        self.out.sync_data()?;
        Ok(a)
    }
    pub fn finish(&mut self, interrupted: bool) -> io::Result<()> {
        if self.current.is_some() {
            self.end(End::Interrupted)?;
        }
        self.summary.print();
        self.add(Evidence::Finished { interrupted })?;
        self.out.sync_data()
    }
}

fn describe(a: &Assessment, cause: End, r: &ResultSummary, comparison: Option<&Comparison>) {
    println!(
        "  {:?} {:?}  {:?} ({cause:?}) at {:?} after {} ms",
        a.goal, a.variant, r.grade, r.step, r.elapsed_ms
    );
    for (step, grade) in &r.checks {
        if *grade != Grade::Skipped {
            println!("    {step:?}  {grade:?}");
        }
    }
    if let Some(c) = comparison {
        println!(
            "  Compared with trial {} ({:?}, {:?})",
            c.reference, c.reference_variant, c.reference_grade
        );
        if c.newly_passing.is_empty() && c.no_longer_passing.is_empty() {
            println!("    Same checks passed.");
        }
        for step in &c.newly_passing {
            println!("    Newly passing  {step:?}");
        }
        for step in &c.no_longer_passing {
            println!("    No longer passing  {step:?}");
        }
        if let Some(delta) = c.association_to_input_delta_ms {
            println!("    Time from association to input  {delta:+} ms change");
        }
    }
    if let Some(pairing) = &r.pairing {
        println!("  {}", pairing.finding.explain());
        ui::first_reply(a, pairing);
        println!(
            "  {} sync requests, {} replies submitted, {} positive and {} negative pairing reports",
            pairing.requests, pairing.submitted, pairing.acknowledged, pairing.negative
        );
        if pairing.saved {
            println!("  Xax saved a controller to the profile.");
        }
    }
    if let Some(reason) = r.last_failure {
        println!("  Last setup failure  {reason:?}");
    }
    if let Some(ms) = r.first_input_ms {
        println!("  First encrypted input at {ms} ms, {} reports", r.reports);
    } else if r.associations > 0 {
        println!(
            "  {} association attempts, {} polls, {} positive and {} negative TX reports",
            r.associations, r.polls, r.ack_reports, r.negative_reports
        );
    }
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or unsupported Xax diagnostic",
    )
}

pub(in crate::session::wifi) fn replay(path: &Path, verbose: bool) -> io::Result<()> {
    let file = File::options()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > MAX_LOG {
        return Err(invalid());
    }
    read(BufReader::new(file), verbose)
}

fn read(mut input: impl BufRead, verbose: bool) -> io::Result<()> {
    let mut summary = ui::Summary::default();
    let (mut seq, mut last, mut attempt, mut total) = (0, 0, 0u16, 0);
    let mut current: Option<Assessment> = None;
    let mut selection = None;
    let mut comparisons = Comparisons::default();
    let mut finished = false;
    let mut line = Vec::new();
    loop {
        line.clear();
        let len = input
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if len == 0 {
            break;
        }
        total += len as u64;
        if finished || len > MAX_LINE || total > MAX_LOG {
            return Err(invalid());
        }
        if !line.ends_with(b"\n") {
            break;
        }
        let row: Record = serde_json::from_slice(&line).map_err(|_| invalid())?;
        if row.seq != seq
            || row.us < last
            || (seq == 0) != matches!(row.data, Evidence::Header { .. })
        {
            return Err(invalid());
        }
        last = row.us;
        seq += 1;
        if matches!(row.data, Evidence::Begin { .. }) {
            attempt = attempt.checked_add(1).ok_or_else(invalid)?;
        }
        if row.attempt != attempt {
            return Err(invalid());
        }
        match row.data {
            Evidence::Header { schema: SCHEMA, .. } => ui::section(&format!(
                "Xax Wi-Fi diagnostics  |  Offline replay v{SCHEMA}"
            )),
            Evidence::Card {
                fixture,
                mut selected,
            } if selection.is_none() && attempt == 0 => {
                // Older captures derived the rate from delivery.
                selected.driver_rate |= selected.driver_uapsd;
                if fixture.channels.len() > 12 {
                    return Err(invalid());
                }
                let now = fixture.selection();
                let info = &fixture.report;
                // Replay can receive untrusted files. Keep control characters
                // out of the terminal even in the short hardware heading.
                fn label(value: &serde_json::Value) -> &str {
                    value
                        .as_str()
                        .filter(|s| {
                            !s.is_empty()
                                && s.len() <= 64
                                && s.bytes().all(|b| {
                                    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')
                                })
                        })
                        .unwrap_or("unknown")
                }
                println!(
                    "  {}  |  {}:{}  |  Linux {}",
                    label(&info["driver"]),
                    label(&info["hardware"]["vendor"]),
                    label(&info["hardware"]["product"]),
                    label(&info["kernel"])
                );
                if verbose {
                    println!("Recorded policy {selected:?}\nCurrent policy  {now:?}");
                }
                if now != selected {
                    println!("  Radio policy has changed since capture.");
                    if now.driver_rate && !now.driver_uapsd && !selected.driver_rate {
                        println!(
                            "  This build starts with host replies and driver-selected rates."
                        );
                    }
                    if now.prepare_first_pairing && !selected.prepare_first_pairing {
                        println!("  This build can prepare a temporary station at the first sync.");
                    }
                }
                selection = Some(now);
            }
            Evidence::Requested { goal, shared }
                if current.is_none() && selection.is_some() && attempt == 0 =>
            {
                println!(
                    "  {}  |  {} Wi-Fi",
                    ui::goal_name(goal),
                    if shared { "Shared" } else { "Dedicated" }
                );
            }
            Evidence::Profile { empty }
                if current.is_none() && selection.is_some() && attempt == 0 =>
            {
                println!(
                    "  {}",
                    if empty {
                        "Profile started empty."
                    } else {
                        "Profile already contained saved controllers."
                    }
                );
            }
            Evidence::Check {
                step,
                grade,
                reason,
                errno,
            } => {
                if verbose || errno.is_some() || grade == Grade::Fail {
                    println!(
                        "  {step:?}  {grade:?}  {reason:?}{}",
                        errno.map_or(String::new(), |n| format!(" (errno {n})"))
                    );
                } else {
                    ui::check(step, grade, reason);
                }
            }
            Evidence::Begin { goal, variant } if current.is_none() && selection.is_some() => {
                current = Some(Assessment::new(goal, variant, last));
                ui::trial(attempt, goal, variant);
            }
            Evidence::End {
                cause,
                result,
                comparison,
            } => {
                let a = current.take().ok_or_else(invalid)?;
                let score = a.result(last, cause);
                let differences = comparisons.compare(attempt, &a, &score);
                summary.record(&a, &score);
                if verbose {
                    describe(&a, cause, &score, differences.as_ref());
                } else {
                    ui::result(&a, cause, &score);
                }
                if result != score || comparison != differences {
                    println!("  Outcome changed under current scoring rules.");
                }
                let caps = selection.ok_or_else(invalid)?;
                if let Some(count) = a.resync_threshold(caps) {
                    println!(
                        "  After two misses, {count} recorded polls without Hello met the\n  threshold for a fresh sync. Recovery needs a live test."
                    );
                }
                if let Some(plan) = a.config {
                    let predicted = Config::select(
                        caps,
                        a.goal,
                        a.variant,
                        plan.shared,
                        plan.go,
                        plan.channel,
                        plan.up,
                    );
                    // A combined trial intentionally carries forward settings
                    // from a prior attempt. A single variant cannot reconstruct it.
                    if predicted != Some(plan)
                        && verbose
                        && !(plan.shared && caps.adaptive_setup && a.variant != Variant::Baseline)
                    {
                        println!("  Current TX settings for this trial  {predicted:?}");
                    }
                    if score.grade == Grade::Pass && verbose {
                        let default = Config::select(
                            caps,
                            a.goal,
                            Variant::Baseline,
                            plan.shared,
                            plan.go,
                            plan.channel,
                            plan.up,
                        );
                        if default == Some(plan) {
                            println!(
                                "  Current default TX settings match this passing configuration."
                            );
                        } else {
                            println!(
                                "  This passing configuration differs from the current default TX settings."
                            );
                        }
                    }
                }
                let alternatives = a.comparisons(cause, caps);
                if verbose && !alternatives.is_empty() {
                    println!("  Candidate comparisons {alternatives:?}");
                }
            }
            Evidence::Finished { interrupted } if current.is_none() => {
                if interrupted {
                    println!("Capture interrupted.");
                }
                finished = true;
            }
            Evidence::Header { .. }
            | Evidence::Card { .. }
            | Evidence::Finished { .. }
            | Evidence::Begin { .. } => return Err(invalid()),
            event => {
                match &event {
                    Evidence::Enrollment {
                        state: Milestone::PreviouslySaved,
                        ..
                    } if verbose => println!("  This controller was already saved before sync."),
                    Evidence::Enrollment {
                        state: Milestone::NewToProfile,
                        ..
                    } if verbose => println!("  This controller had no saved entry before sync."),
                    // Older captures reused the restart marker for both prompts.
                    Evidence::Enrollment {
                        state: Milestone::RestartRequested,
                        ..
                    } if verbose && current.as_ref().is_some_and(|a| a.enrollment.recovering()) => {
                        println!("  Pairing  Sync requested again (legacy restart marker).");
                    }
                    Evidence::Resync { polls, trigger } => {
                        use pairing::ResyncTrigger::*;
                        let action = match trigger {
                            FreshRequest => "Received a fresh sync",
                            PollStall => "Requested a fresh sync",
                            LinkLost => "Link lost. Requested a fresh sync",
                        };
                        println!("  {action} after two missed replies and {polls} polls.");
                    }
                    Evidence::HostFallback { polls } => {
                        println!("  Switched to host replies after {polls} polls without Hello.")
                    }
                    Evidence::Plan { config } if !verbose => ui::settings(config),
                    _ if !verbose => (),
                    Evidence::Step { step } => println!(
                        "  +{} µs  {step:?}",
                        row.us
                            .saturating_sub(current.as_ref().ok_or_else(invalid)?.start)
                    ),
                    Evidence::Enrollment { state, errno } => println!(
                        "  Pairing  {state:?}{}",
                        errno.map_or(String::new(), |n| format!(" (errno {n})"))
                    ),
                    Evidence::Plan { config } => println!("  {config:?}"),
                    Evidence::Controller {
                        vendor,
                        product,
                        firmware,
                    } => println!("  Controller {vendor:04x}:{product:04x}, firmware {firmware:?}"),
                    Evidence::Request { retry, dbm } => {
                        println!("  Pairing request, retry {retry}, signal {dbm:?}")
                    }
                    Evidence::SendError {
                        route,
                        subtype,
                        errno,
                        timed_out,
                    } => println!(
                        "  Send error on {route:?}, subtype {subtype:#x}, errno {errno:?}, timeout {timed_out}"
                    ),
                    Evidence::Submitted { route, accepted } => {
                        println!("  Pairing via {route:?}, submitted {accepted}")
                    }
                    Evidence::Status {
                        reply,
                        ack,
                        netlink,
                        rate_500kbps,
                        retries,
                    } => println!(
                        "  {reply:?} ACK {ack}, nl80211 {netlink}, rate in 500 kb/s {rate_500kbps:?}, retries {retries:?}"
                    ),
                    Evidence::Transfer {
                        security,
                        sending,
                        done,
                        total,
                    } => println!(
                        "  Incomplete transfer, security {security}, outbound {sending}, {done}/{total} bytes"
                    ),
                    Evidence::Transport { counters } => println!(
                        "  Monitor reads {:?}, socket drops {:?}",
                        counters["reads"].as_u64(),
                        counters["socket_drops"].as_u64()
                    ),
                    Evidence::Kernel {
                        command,
                        errno,
                        attribute,
                        offset,
                        missing,
                    } => println!(
                        "  nl80211 {command} errno {errno}, attribute {attribute:?}, offset {offset:?}, missing {missing:?}"
                    ),
                    Evidence::Isolation {
                        phase,
                        station_rx,
                        monitor_rx,
                        misses,
                    } => println!(
                        "  {phase:?} RX {station_rx}, monitor {monitor_rx}, missed {misses}"
                    ),
                    _ => (),
                }
                if let Some(a) = &mut current {
                    a.observe(last, &event);
                } else if !matches!(
                    event,
                    Evidence::Isolation { .. }
                        | Evidence::Kernel { .. }
                        | Evidence::Link { .. }
                        | Evidence::Overflow { .. }
                ) {
                    return Err(invalid());
                }
            }
        }
    }
    if seq == 0 {
        return Err(invalid());
    }
    if !finished {
        println!("Incomplete capture. Replayed {seq} complete records.");
        if let Some(a) = current {
            let score = a.result(last, End::Interrupted);
            if verbose {
                describe(&a, End::Interrupted, &score, None);
            } else {
                ui::result(&a, End::Interrupted, &score);
            }
        }
    }
    summary.print();
    if !verbose {
        println!("\nAdd --verbose after the file for protocol events and settings.");
    }
    Ok(())
}
