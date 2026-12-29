// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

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
    path: PathBuf,
    pub trace: Option<air::Trace>,
    pub partner: Option<observer::Partner>,
    pub independent: Option<u32>,
    watch: Option<host::Watch>,
    trial: correlate::Trial,
    start: Instant,
    seq: u64,
    attempt: u16,
    current: Option<Assessment>,
    comparisons: Comparisons,
    summary: ui::Summary,
    overview: overview::Overview,
    length: u64,
}

pub(in crate::session::wifi) fn private_file(path: &Path) -> io::Result<File> {
    let out = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    if nix::unistd::Uid::effective().is_root()
        && let Some(uid) = std::env::var("SUDO_UID")
            .or_else(|_| std::env::var("PKEXEC_UID"))
            .ok()
            .and_then(|s| s.parse().ok())
    {
        nix::unistd::fchown(&out, Some(nix::unistd::Uid::from_raw(uid)), None)?;
    }
    Ok(out)
}

impl Log {
    pub fn create(path: &Path) -> io::Result<Self> {
        let out = private_file(path)?;
        let mut log = Self {
            out,
            path: path.to_owned(),
            trace: None,
            partner: None,
            independent: None,
            watch: None,
            trial: correlate::Trial::default(),
            start: Instant::now(),
            seq: 0,
            attempt: 0,
            current: None,
            comparisons: Comparisons::default(),
            summary: ui::Summary::default(),
            overview: overview::Overview::default(),
            length: 0,
        };
        log.add(Evidence::Header {
            schema: SCHEMA,
            xax: crate::VERSION.into(),
            release: !cfg!(debug_assertions),
        })?;
        Ok(log)
    }
    pub fn watch(&mut self, port: &str) -> io::Result<()> {
        match host::Watch::start(port, self.start) {
            Ok(watch) => self.watch = Some(watch),
            Err(_) => self.add(Evidence::Host {
                at_us: self.us(Instant::now()),
                event: host::Event::Unavailable,
            })?,
        }
        Ok(())
    }

    fn host_events(&mut self) -> io::Result<()> {
        while let Some((at_us, event)) = self
            .watch
            .as_ref()
            .and_then(|watch| watch.events.try_recv().ok())
        {
            event.show(at_us);
            self.write(self.us(Instant::now()), Evidence::Host { at_us, event })?;
        }
        Ok(())
    }

    pub fn enable_capture(&mut self) -> io::Result<()> {
        self.trace = Some(self.checked(Step::Capture, air::Trace::create(&self.path))?);
        Ok(())
    }

    pub fn dual(
        &mut self,
        candidate: observer::Candidate,
        stop: &std::sync::Arc<AtomicBool>,
    ) -> io::Result<()> {
        self.trace = Some(self.checked(Step::Capture, air::Trace::open(&self.path, true))?);
        self.partner = Some(observer::Partner::start(candidate, stop)?);
        Ok(())
    }

    pub fn sample(&mut self, sample: live::Sample) -> io::Result<()> {
        self.flush()?;
        let us = self.us(Instant::now());
        sample.show(us, false);
        self.write(us, Evidence::Live { sample })?;
        self.host_events()
    }

    pub fn release_observer(&mut self) -> io::Result<()> {
        self.independent = None;
        if let Some(mut partner) = self.partner.take() {
            let outcome = self.checked(Step::Cleanup, partner.finish())?;
            if let Some(e) = outcome.failure {
                self.error(Step::Observer, &e)?;
            }
            if let Some(e) = outcome.cleanup {
                return self.checked(Step::Cleanup, Err(e));
            }
            self.check(Step::Cleanup, Grade::Pass, Reason::Complete)?;
        }
        Ok(())
    }

    pub fn prepare_observer(
        &mut self,
        channel: u8,
        live: bool,
        stop: &AtomicBool,
    ) -> io::Result<bool> {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let Some(owner) = &self.partner else {
            return Ok(true);
        };
        self.independent = owner.tune(channel);
        if self.independent.is_some() {
            return Ok(true);
        }
        self.release_observer()?;
        observer::fallback(self, live, stop)
    }

    pub fn monitor<T>(
        &mut self,
        monitor: u32,
        mac: Mac,
        channel: u8,
        independent: bool,
        stop: &AtomicBool,
        run: impl FnOnce(&mut Self, Option<&air::Worker>) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.trace.is_none() {
            return run(self, None);
        }
        let mut other = None;
        if !independent && let Some(second) = self.independent {
            match air::Reader::start(
                self.trace.as_ref().unwrap(),
                self.start,
                second,
                mac,
                channel,
                true,
                self.partner.as_ref().map(|p| p.expired.clone()),
            ) {
                Ok(reader) => other = Some(reader),
                Err(e) => {
                    self.error(Step::Observer, &e)?;
                    self.release_observer()?;
                    if !observer::fallback(self, false, stop)? {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                }
            }
        }
        let reader = match air::Reader::start(
            self.trace.as_ref().unwrap(),
            self.start,
            monitor,
            mac,
            channel,
            independent,
            self.partner
                .as_ref()
                .filter(|_| independent)
                .map(|p| p.expired.clone()),
        ) {
            Ok(reader) => Some(reader),
            Err(error) => {
                self.error(Step::Capture, &error)?;
                if independent {
                    return Err(error);
                }
                println!("  Continuing the controller test without local capture.");
                None
            }
        };
        let result = run(self, reader.as_ref());
        // Stop both workers even on a failed or cancelled controller run.
        let primary = reader.map(air::Worker::finish).transpose();
        let secondary = other.map(air::Worker::finish).transpose();
        let saved = (|| {
            let mut batches = [None, None];
            for (i, batch) in [primary, secondary].into_iter().enumerate() {
                match batch {
                    Ok(b) => batches[i] = b,
                    Err(e) if independent => return Err(e),
                    Err(e) => self.error(Step::Capture, &e)?,
                }
            }
            let [a, b] = &batches;
            if a.is_none() && b.is_none() {
                return Ok(());
            }
            self.flush()?;
            if !independent {
                for details in self.trial.compare(
                    a.as_ref(),
                    b.as_ref(),
                    self.us(Instant::now()),
                    self.partner
                        .as_ref()
                        .is_some_and(observer::Partner::finished),
                ) {
                    details.show(false);
                    self.add(Evidence::Delivery {
                        details: Box::new(details),
                    })?;
                }
            }
            let write = self.trace.as_mut().unwrap().save(a.as_ref(), b.as_ref());
            for batch in batches.into_iter().flatten() {
                batch.summary.show();
                self.add(Evidence::WirelessCapture {
                    summary: batch.summary,
                })?;
                if let Some(e) = batch.error {
                    if independent {
                        return Err(e);
                    }
                    self.error(Step::Capture, &e)?;
                }
            }
            write
        })();
        if let Err(error) = saved {
            self.error(Step::Capture, &error)?;
            if independent {
                return result.and(Err(error));
            }
        }
        result
    }

    fn us(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.start).as_micros() as u64
    }
    fn write(&mut self, us: u64, data: Evidence) -> io::Result<()> {
        if let Some(a) = &mut self.current {
            if self.trace.is_some() {
                self.trial.observe(us, &data)
            }
            a.observe(us, &data);
        }
        self.overview.observe(us, &data);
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
        self.host_events()?;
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
        self.overview.record(&a, &result, now);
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
        if let Some(w) = self.watch.as_mut() {
            w.stop()
        }
        self.summary.print();
        self.add(Evidence::Finished { interrupted })?;
        self.overview.show();
        self.out.sync_data()
    }
}

fn describe(a: &Assessment, cause: End, r: &ResultSummary, comparison: Option<&Comparison>) {
    println!(
        "  {:?} {:?}  {:?} ({cause:?}) at {} after {} ms",
        a.goal,
        a.variant,
        r.grade,
        r.step.milestone(),
        r.elapsed_ms
    );
    a.timeline.show(true);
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
        println!("  Last setup failure  {}", reason.failure_label());
    }
    if let Some(ms) = r.first_input_ms {
        println!(
            "  First encrypted input {ms} ms after trial start, {} reports",
            r.reports
        );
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
    inspect(path, verbose).map(drop)
}

pub(in crate::session::wifi) fn compare(first: &Path, second: &Path) -> io::Result<()> {
    let a = inspect(first, false)?;
    let b = inspect(second, false)?;
    a.compare(&b);
    Ok(())
}

fn inspect(path: &Path, verbose: bool) -> io::Result<overview::Overview> {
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

fn read(mut input: impl BufRead, verbose: bool) -> io::Result<overview::Overview> {
    let mut overview = overview::Overview::default();
    let mut summary = ui::Summary::default();
    let (mut seq, mut last, mut attempt, mut total) = (0, 0, 0u16, 0);
    let mut current: Option<Assessment> = None;
    let mut selection = None;
    let mut receiver = false;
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
        overview.observe(row.us, &row.data);
        match row.data {
            Evidence::Delivery { details } if current.is_some() => details.show(verbose),
            Evidence::Delivery { .. } => return Err(invalid()),
            Evidence::Host { at_us, event }
                if at_us <= row.us && (receiver || selection.is_some()) =>
            {
                event.show(at_us)
            }
            Evidence::Host { .. } => return Err(invalid()),
            Evidence::Header { schema: SCHEMA, .. } => ui::section(&format!(
                "Xax Wi-Fi diagnostics  |  Offline replay v{SCHEMA}"
            )),
            Evidence::Live { sample }
                if attempt == 0
                    && (receiver || selection.is_some())
                    && interface::CHANNELS.contains(&sample.channel) =>
            {
                sample.show(row.us, verbose)
            }
            Evidence::WirelessCapture { summary }
                if interface::CHANNELS.contains(&summary.channel)
                    && (current.is_some()
                        || summary.independent
                            && attempt == 0
                            && (receiver || selection.is_some())) =>
            {
                summary.show();
            }
            Evidence::Receiver { info } if !receiver && selection.is_none() && attempt == 0 => {
                receiver = true;
                info.show();
            }
            Evidence::Card {
                fixture,
                mut selected,
            } if selection.is_none() && attempt == 0 => {
                // Older captures derived the rate from delivery.
                selected.driver_rate |= selected.driver_uapsd;
                let station_only = fixture.station_only.as_deref().unwrap_or_default();
                if fixture.channels.len() + station_only.len() > interface::CHANNELS.len()
                    || station_only.iter().any(|ch| {
                        !interface::CHANNELS.contains(ch) || fixture.channels.contains(ch)
                    })
                    || fixture.receiver != receiver
                {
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
                if !fixture.receiver
                    && let Some(value) = info.get("timing_profiles")
                    && let Ok(timings) =
                        serde_json::from_value::<super::super::profiles::Export>(value.clone())
                {
                    timings.describe();
                }
                if verbose {
                    println!("Recorded policy {selected:?}\nCurrent policy  {now:?}");
                }
                if let Some(ch) = now.separate_channel {
                    println!(
                        "  Wi-Fi stays connected. Xbox uses a separate Wi-Fi Direct group on channel {ch}."
                    );
                } else if fixture.station_only.is_none()
                    && fixture
                        .mhz
                        .and_then(interface::xbox_channel)
                        .is_some_and(|ch| ch >= 36 && !fixture.channels.contains(&ch))
                {
                    println!(
                        "  This capture lacks station-only channel permissions. The shared role is unknown."
                    );
                    selected.shared_go = None;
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
                overview.record(&a, &score, last);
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
                        && !(caps.adaptive_setup && a.variant != Variant::Baseline)
                    {
                        println!("  Current TX settings for this trial  {predicted:?}");
                    }
                    if score.grade == Grade::Pass && verbose {
                        let default = plan.baseline(caps, a.goal);
                        if default.is_none() {
                            println!(
                                "  No default configuration could be determined for this trial."
                            );
                        } else if default == Some(plan) {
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
            | Evidence::Live { .. }
            | Evidence::WirelessCapture { .. }
            | Evidence::Receiver { .. }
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
                    Evidence::Transport { counters } => ui::transport(counters, verbose),
                    Evidence::Pacing { sample, selected } => ui::pacing(sample, *selected),
                    _ if !verbose => (),
                    Evidence::Sample {
                        reports,
                        active,
                        signal_dbm,
                        max_gap_us,
                        ..
                    } => println!(
                        "  Input reports {reports}, active {active}, signal {signal_dbm:?} dBm, maximum gap {max_gap_us:?} µs"
                    ),
                    Evidence::Polls { count } => println!("  Controller polls {count}"),
                    Evidence::EncryptionReply { attempt, submitted } => println!(
                        "  @{} µs  Encryption reply {attempt:?}, submitted {submitted}",
                        row.us
                    ),
                    Evidence::UnmatchedTx { copy } => {
                        print!("  @{} µs", row.us);
                        copy.show();
                    }
                    Evidence::ProtectedFrame {
                        sequence,
                        tid,
                        retry,
                        signal_dbm,
                        body_bytes,
                        rejection,
                    } => {
                        let outcome = rejection.map_or_else(
                            || "authenticated".into(),
                            |r| format!("rejected ({})", r.description()),
                        );
                        println!(
                            "  @{} µs  Protected RX {outcome}, Wi-Fi sequence {sequence}, TID {tid}, retry {retry}, {body_bytes} body bytes, signal {signal_dbm:?}",
                            row.us
                        );
                    }
                    Evidence::SetupTx {
                        command,
                        sequence,
                        submitted,
                        errno,
                    } => println!(
                        "  @{} µs  Protected {command:?}, Wi-Fi sequence {sequence}, submitted {submitted}, errno {errno:?}",
                        row.us
                    ),
                    Evidence::FirstRx { kind, signal_dbm } => println!(
                        "  @{} µs  First {kind:?} processed after reply submission, signal {signal_dbm:?}",
                        row.us
                    ),
                    Evidence::Overflow { lost } => println!("  Dropped {lost} diagnostic events"),
                    Evidence::ProtectedSetup {
                        connected,
                        counters,
                    } => ui::protected(*connected, counters),
                    Evidence::Failure { reason } => {
                        println!("  Setup failure  {}", reason.failure_label())
                    }
                    Evidence::Removed { polls } => {
                        println!("  Association ended after {polls} polls")
                    }
                    Evidence::Step { step } => println!("  @{} µs  {}", row.us, step.milestone()),
                    Evidence::Enrollment { state, errno } => println!(
                        "  Pairing  {state:?}{}",
                        errno.map_or(String::new(), |n| format!(" (errno {n})"))
                    ),
                    Evidence::Plan { config } => println!("  {config:?}"),
                    Evidence::Metadata {
                        protected,
                        bytes,
                        accepted,
                    } => println!(
                        "  Metadata {bytes} bytes, protected {protected}, accepted {accepted}"
                    ),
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
                        "  {reply:?} TX report, ACK {ack}, nl80211 {netlink}, rate in 500 kb/s {rate_500kbps:?}, retries {retries:?}"
                    ),
                    Evidence::Transfer {
                        security,
                        sending,
                        done,
                        total,
                    } => println!(
                        "  Incomplete transfer, security {security}, outbound {sending}, {done}/{total} bytes"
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
    overview.show();
    if !verbose {
        println!("\nAdd --verbose after the file for protocol events and settings.");
    }
    Ok(overview)
}
