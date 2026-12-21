//! Guided diagnostics. Saving a verified shared configuration is opt-in.
//! The offline reader shares the policy engine and evidence reducer only.
mod enrollment;
mod evidence;
mod log;
mod suite;
mod trial;
mod ui;

use super::*;
pub(in crate::session) use evidence::guiding;
use evidence::{Capture, Config, End, Goal, Grade, Reason, Variant};
pub(super) use evidence::{Evidence, ReplyKind, Route, Step, mark, step};
use log::Log;
pub(super) use log::replay;
use std::{
    io::{IsTerminal, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

pub(in crate::session) use enrollment::{Milestone, milestone, pairing_finished, save_failed};

pub(in crate::session) fn hello(identity: crate::gip::Identity) {
    step(Step::Hello);
    mark(Evidence::Controller {
        vendor: identity.vendor(),
        product: identity.product(),
        firmware: identity.firmware(),
    });
}
pub(in crate::session) fn metadata(protected: bool) {
    step(if protected {
        Step::ProtectedMetadata
    } else {
        Step::Metadata
    });
}
pub(in crate::session) fn confirmed() {
    step(Step::Confirmed);
}
pub(in crate::session) fn delivered() {
    step(Step::Input);
}
pub(in crate::session) fn failure(reason: crate::session::Retirement) {
    use crate::session::Retirement::*;
    let reason = match reason {
        Reset => Reason::Reset,
        InactiveStatus => Reason::Inactive,
        Authentication | SecurityTimeout => Reason::Timeout,
        SecurityFailed => Reason::AuthenticationFailed,
        ActiveStatus => Reason::NoActiveStatus,
        FirstInput => Reason::NoInput,
        Configuration => Reason::Configuration,
        Metadata => Reason::MetadataTimeout,
        RejectedMetadata(_) => Reason::MetadataRejected,
        InputFailed => Reason::LinuxInput,
    };
    mark(Evidence::Failure { reason });
}
pub(in crate::session) fn authenticating() {
    step(Step::Authentication);
}
pub(in crate::session) fn expired(security: bool, sending: bool, done: usize, total: usize) {
    mark(Evidence::Transfer {
        security,
        sending,
        done,
        total,
    });
}
pub(super) fn send_error(route: Route, subtype: u16, e: &io::Error) {
    mark(Evidence::SendError {
        route,
        subtype,
        errno: e.raw_os_error(),
        timed_out: e.kind() == io::ErrorKind::TimedOut,
    });
}
pub(super) fn status(reply: ReplyKind, ack: bool, netlink: bool, tx: Option<frames::PairingTx>) {
    mark(Evidence::Status {
        reply,
        ack,
        netlink,
        rate_500kbps: tx.and_then(|v| v.rate_500kbps),
        retries: tx.and_then(|v| v.retries),
    });
}
pub(super) fn kernel(
    command: u8,
    errno: i32,
    attribute: Option<u16>,
    offset: Option<u32>,
    missing: Option<u32>,
) {
    mark(Evidence::Kernel {
        command,
        errno,
        attribute,
        offset,
        missing,
    });
}

const HELP: &str = "Usage: xax wifi diagnose [INTERFACE] [--report-only] [--output FILE]

Use one controller. Select a card if prompted. Choose a saved controller,
first pairing (no saved controller needed), or a radio-only test.
Active tests require administrator access and can interrupt Wi-Fi.
Keep another connection available.
After a successful shared reconnect, you may be offered the option
to remember the verified settings for this controller.
Without a terminal or with --report-only, only inspect capabilities.
Xax creates one new JSONL file locally and never uploads it.
Review it with xax wifi replay FILE. Add --verbose for the full trace.";

fn answer(prompt: &str, stop: Option<&AtomicBool>) -> io::Result<String> {
    use nix::poll::{PollFd, PollFlags, poll};
    use std::os::fd::AsFd;
    if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
        return Ok(String::new());
    }
    ui::prompt(prompt);
    io::stdout().flush()?;
    let mut text = String::new();
    let input = io::stdin();
    // signal-hook sets a flag and read_line may otherwise wait for Enter
    // after Ctrl-C. The guided prompts only run on a terminal.
    if let Some(stop) = stop {
        let mut fds = [PollFd::new(input.as_fd(), PollFlags::POLLIN)];
        loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(String::new());
            }
            match poll(&mut fds, 100u16) {
                Ok(0) | Err(nix::errno::Errno::EINTR) => (),
                Err(e) => return Err(e.into()),
                Ok(_) => break,
            }
        }
    }
    input.read_line(&mut text)?;
    Ok(text.trim().to_ascii_lowercase())
}

fn choose(name: Option<String>, interactive: bool) -> io::Result<Option<String>> {
    if name.is_some() {
        return Ok(name);
    }
    let mut names = toggle::cards()?;
    if names.len() < 2 {
        return Ok(names.pop());
    }
    if !interactive {
        return Err(io::Error::other(format!(
            "choose a Wi-Fi card with xax wifi diagnose INTERFACE. Available cards: {}",
            names.join(", ")
        )));
    }
    ui::section("Choose your Wi-Fi card");
    for (i, n) in names.iter().enumerate() {
        println!("  {}  {n}", i + 1);
    }
    let n = answer("Select a Wi-Fi card by number.", None)?
        .parse::<usize>()
        .ok()
        .and_then(|v| v.checked_sub(1));
    n.and_then(|i| names.get(i).cloned())
        .map(Some)
        .ok_or_else(|| io::Error::other("no card selected"))
}

// The tray starts this small, unprivileged parent in a new terminal.
// Keep the result visible even if the normal command execs sudo, fails
// early, or handles Ctrl-C while restoring the radio.
fn from_tray() -> io::Result<()> {
    let _interrupt = crate::stop_signals()?;
    let result = (|| {
        let home = std::env::home_dir()
            .filter(|p| p.is_absolute())
            .ok_or_else(|| io::Error::other("cannot find your home directory"))?;
        Command::new(std::env::current_exe()?)
            .args(["wifi", "diagnose"])
            .current_dir(home)
            .status()
    })();
    if let Err(e) = &result {
        eprintln!("Could not start diagnostics ({e}). Run xax wifi diagnose manually.");
    }
    if io::stdin().is_terminal() {
        answer("Press Enter to close this window.", None)?;
    }
    result.map(drop)
}

pub(super) fn command(args: &[String]) -> io::Result<()> {
    if matches!(args, [arg] if arg == "--from-tray") {
        return from_tray();
    }
    if matches!(args,[arg] if matches!(arg.as_str(),"-h"|"--help")) {
        println!("{HELP}");
        return Ok(());
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, HELP);
    let (mut name, mut report, mut output) = (None, false, None::<PathBuf>);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--report-only" if !report => report = true,
            "--output" if output.is_none() => {
                output = Some(
                    args.next()
                        .filter(|s| !s.is_empty() && !s.starts_with('-'))
                        .ok_or_else(invalid)?
                        .into(),
                )
            }
            n if name.is_none() && interface::valid_name(n) => name = Some(n.to_owned()),
            _ => return Err(invalid()),
        }
    }
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let name = choose(name, interactive)?;
    report |= !interactive;
    if let Some(n) = &name
        && !report
        && !nix::unistd::Uid::effective().is_root()
    {
        ui::section("Xax Wi-Fi diagnostics");
        println!(
            "  Active tests on {n} need sudo and can interrupt Wi-Fi.\n  Keep another connection available.\n  Press Enter for a read-only report."
        );
        if matches!(
            answer("Continue to active test options? [y/N]", None)?.as_str(),
            "y" | "yes"
        ) {
            let mut cmd = Command::new("sudo");
            cmd.arg("--")
                .arg(std::env::current_exe()?)
                .args(["wifi", "diagnose", n]);
            if let Some(path) = &output {
                cmd.arg("--output").arg(path);
            }
            let error = cmd.exec();
            eprintln!("Cannot start sudo ({error}). Collecting a read-only report.");
        }
        report = true;
    }
    let path = output.unwrap_or_else(|| {
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        format!("xax-diagnostic-{t}.jsonl").into()
    });
    let mut log = Log::create(&path)?;
    ui::section("Xax Wi-Fi diagnostics");
    println!("  Saving one local report to {}", path.display());
    let stop = crate::stop_signals()?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    let result = match name {
        Some(name) => guide(&mut log, &name, report, &stop),
        None => log
            .check(Step::Discovery, Grade::Fail, Reason::NoCard)
            .and_then(|_| {
                Err(io::Error::other(
                    "no computer Wi-Fi card found. Xbox receivers are excluded",
                ))
            }),
    };
    log.finish(stop.load(Ordering::Relaxed))?;
    ui::action(
        "Attach this file to your Xax issue",
        &format!(
            "{}\nNothing was uploaded.",
            std::path::absolute(&path)?.display()
        ),
    );
    result
}

fn guide(log: &mut Log, name: &str, report: bool, stop: &AtomicBool) -> io::Result<()> {
    let fixture = log.checked(Step::Discovery, interface::fixture::capture(name))?;
    let selected = fixture.selection();
    println!(
        "  Card {name}  |  Driver {}",
        fixture.report["driver"].as_str().unwrap_or("unknown")
    );
    let policy = fixture.policy();
    let tx = fixture.tx;
    log.add(Evidence::Card {
        fixture: Box::new(fixture),
        selected,
    })?;
    log.check(Step::Discovery, Grade::Pass, Reason::Complete)?;
    let supported = selected.dedicated || selected.shared_go.is_some();
    log.check(
        Step::Capabilities,
        if supported { Grade::Pass } else { Grade::Fail },
        if supported {
            Reason::Complete
        } else {
            Reason::Ineligible
        },
    )?;
    if report || !supported {
        return log.check(
            Step::Beacon,
            Grade::Skipped,
            if report {
                Reason::ReadOnly
            } else {
                Reason::Ineligible
            },
        );
    }
    if crate::watch::dongle_present(&log.checked(Step::Discovery, usb::adapters())?) {
        println!("Unplug Xbox receivers before active testing.");
        return log.check(Step::Beacon, Grade::Skipped, Reason::Dongle);
    }
    let path = Path::new("/sys/class/net").join(name);
    let link = log.checked(Step::Station, interface::link(&path))?;
    let mode = match link {
        interface::Link::Blocked => {
            return log.check(Step::Beacon, Grade::Skipped, Reason::Blocked);
        }
        interface::Link::Connected => Mode::Share,
        interface::Link::Disconnected => Mode::Dedicated(None),
    };
    if mode == Mode::Share {
        println!(
            "  Shared mode can interrupt Wi-Fi even after Xax exits.\n  Keep another way to reach this computer. Xax may move to\n  5 GHz temporarily and check the local gateway."
        );
    } else {
        println!(
            "  Dedicated mode uses the disconnected card. Xax may pause\n  automatic connections and temporarily lower the idle station."
        );
    }
    let saved = log.checked(Step::Profile, saved::has_saved(&Bonds::state_dir()?))?;
    println!("  Xax may pause its idle Wi-Fi service and pulse enabled motors.");
    ui::section("Choose a test");
    if saved {
        println!("  [1]  Test a saved controller");
    } else {
        println!("  No saved controllers. Choose 2 for first pairing.\n");
    }
    println!(
        "  [2]  Pair and test a controller\n       Saves the pairing and may replace an existing association.\n  [3]  Test the radio only\n\n  [Enter]  Finish with a read-only report"
    );
    let prompt = if saved {
        "Select a test [1/2/3]."
    } else {
        "Select a test [2/3]."
    };
    let goal = loop {
        match answer(prompt, Some(stop))?.as_str() {
            "1" if saved => break Goal::Saved,
            "2" => break Goal::Pair,
            "3" => break Goal::Radio,
            "" => return log.check(Step::Consent, Grade::Skipped, Reason::Declined),
            "1" => println!("  No controller is saved yet. Choose 2 for first pairing."),
            _ => println!("  Choose a listed number or press Enter for a read-only report."),
        }
    };
    ui::section("Preparing the radio");
    println!(
        "  Leave controllers off until prompted.\n  Press Ctrl-C anytime to stop and keep the report."
    );
    log.check(Step::Consent, Grade::Pass, Reason::Complete)?;
    log.add(Evidence::Requested {
        goal,
        shared: mode == Mode::Share,
    })?;
    let mut suite = log.checked(
        Step::Station,
        suite::Suite::new(name, mode, stop, policy, tx, selected),
    )?;
    suite.run(log, goal)
}

#[cfg(test)]
pub(super) mod tests;
