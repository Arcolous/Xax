// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Guided diagnostics. Saving a verified card configuration is opt-in.
//! The offline reader shares the policy engine and evidence reducer only.
mod air;
mod correlate;
mod enrollment;
mod evidence;
mod exercise;
mod host;
mod live;
mod log;
pub(in crate::session) use live::{associated, installed, telemetry};
mod observer;
mod overview;
mod receiver;
mod suite;
mod transport;
mod trial;
mod ui;

use super::*;
pub(in crate::session) use evidence::guiding;
use evidence::{Capture, Config, End, Goal, Grade, Reason, Variant};
pub(super) use evidence::{
    Confirmation, Evidence, ReplyKind, Route, SetupCommand, SetupRx, Step, mark, step,
};
use log::Log;
pub(super) use log::{compare, private_file, replay};
use std::{
    io::{IsTerminal, Write},
    os::unix::process::CommandExt,
    path::PathBuf,
    process::Command,
};
pub(super) use transport::MonitorCopy;

pub(in crate::session) use enrollment::{Milestone, milestone, pairing_finished, save_failed};

pub(in crate::session) fn hello(identity: crate::gip::Identity) {
    step(Step::Hello);
    mark(Evidence::Controller {
        vendor: identity.vendor(),
        product: identity.product(),
        firmware: identity.firmware(),
    });
}
pub(in crate::session) fn metadata(protected: bool, bytes: usize, accepted: bool) {
    mark(Evidence::Metadata {
        protected,
        bytes,
        accepted,
    });
    if !accepted {
        return;
    }
    step(if protected {
        Step::ProtectedMetadata
    } else {
        Step::Metadata
    });
}
pub(in crate::session) fn verified_identity() {
    step(Step::IdentityVerified);
}
pub(in crate::session) fn verified_finished() {
    step(Step::SecurityFinished);
}
pub(in crate::session) fn confirmed() {
    step(Step::Confirmed);
}
pub(in crate::session) fn protected_capabilities() {
    step(Step::ProtectedCapabilities);
}
pub(in crate::session) fn delivered() {
    step(Step::Input);
}
pub(in crate::session) fn input_size(advertised: usize, received: usize) {
    mark(Evidence::InputSize {
        advertised,
        received,
    });
}
pub(in crate::session) fn failure(reason: crate::session::Retirement) {
    use crate::session::Retirement::*;
    let reason = match reason {
        Reset => Reason::Reset,
        InactiveStatus => Reason::Inactive,
        OpenTimeout | SecurityTimeout => Reason::Timeout,
        SecurityFailed => Reason::AuthenticationFailed,
        ActiveStatus => Reason::NoActiveStatus,
        FirstInput => Reason::NoInput,
        Configuration => Reason::Configuration,
        Metadata => Reason::MetadataTimeout,
        Capabilities => Reason::CapabilitiesTimeout,
        RejectedCapabilities(_) => Reason::CapabilitiesRejected,
        RejectedMetadata(_) => Reason::MetadataRejected,
        InputFailed => Reason::LinuxInput,
    };
    mark(Evidence::Failure { reason });
}
pub(super) fn unresponsive() {
    mark(Evidence::Failure {
        reason: Reason::Unresponsive,
    });
}
pub(super) fn silent() {
    mark(Evidence::Failure {
        reason: Reason::SilentBeforeHello,
    });
}
pub(super) fn transmit_failed() {
    mark(Evidence::Failure {
        reason: Reason::TransmitFailed,
    });
}
pub(in crate::session) fn departure() {
    mark(Evidence::Failure {
        reason: Reason::Disassociation,
    });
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

const HELP: &str =
    "Usage: xax wifi diagnose [INTERFACE | --port PORT [--channel N]] [--output FILE]
                         [--report-only | --capture | --observer INTERFACE]

Use one controller. Select a card or Xbox receiver if prompted.
Use --port with a USB port from xax probe, for example --port 1-2.
--channel N starts receiver tests on a permitted channel, for example 1.
This leaves the saved channel preference intact.
--capture adds a private header-only capture. Choose an optional second card
for simultaneous local and independent streams (.pcapng). If unavailable,
confirm whether to continue locally (.pcap). Receiver controller tests try
channels 1 and 36 when permitted and repeat connections, even after success.
--observer INTERFACE captures a running Xax session for up to 60 seconds
using a separate Wi-Fi card. Works with Linux Wi-Fi and direct USB.
Direct USB comparison requires an existing session using your own firmware.
Xax never obtains firmware for diagnostics. Session-only evidence is available
without a second card.
An idle card is preferred. Taking over a connected card requires an explicit
prompt and NetworkManager. Wi-Fi and remote sessions can disconnect.
Xax attempts to restore the original connection when capture ends.
Radio addresses are replaced. No packet bodies or keys are saved.

Choose a saved controller, first pairing or a radio-only test.
Active tests require administrator access and can interrupt Wi-Fi.
Keep another connection available.
After a successful shared or dedicated reconnect, you may be offered the option
to remember the verified settings for this controller.
Without a terminal or with --report-only, inspect capabilities and confirmed
reply timings without changing the radio. Use sudo to include saved timings.
Xax creates a private JSONL report locally and never uploads it.
Review it with xax wifi replay FILE. Add --verbose for the full trace,
or --compare OTHER for a second report.";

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

#[derive(Debug, Clone)]
enum Target {
    Card(String),
    Receiver(String),
}
impl Target {
    fn label(&self) -> String {
        match self {
            Self::Card(name) => name.clone(),
            Self::Receiver(port) => format!("--port {port}"),
        }
    }
}

fn choose(target: Option<Target>, interactive: bool) -> io::Result<Option<Target>> {
    if let Some(target) = target {
        // Look up only this interface's USB parent. A blocked Xbox
        // station still needs a receiver report, even before admission.
        if let Target::Card(name) = &target
            && let Ok(Some(adapter)) = interface::receiver_adapter(name)
            && match adapter.station() {
                Ok((station, _)) => station == *name,
                Err(e) => e.kind() == io::ErrorKind::NetworkDown,
            }
        {
            return Ok(Some(Target::Receiver(adapter.port)));
        }
        return Ok(Some(target));
    }
    let mut choices: Vec<_> = toggle::cards()?
        .into_iter()
        .map(|name| (Target::Card(name), "Computer Wi-Fi"))
        .collect();
    for adapter in usb::adapters()? {
        let model = adapter.name();
        choices.push((Target::Receiver(adapter.port), model));
    }
    if choices.len() < 2 {
        return Ok(choices.pop().map(|(target, _)| target));
    }
    if !interactive {
        let options = choices
            .iter()
            .map(|(t, _)| t.label())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(io::Error::other(format!(
            "select one diagnostic target with xax wifi diagnose. Available options: {options}"
        )));
    }
    ui::section("Choose your wireless radio");
    for (i, (target, model)) in choices.iter().enumerate() {
        println!("  {}  {model}  {}", i + 1, target.label());
    }
    answer("Select a radio by number.", None)?
        .parse::<usize>()
        .ok()
        .and_then(|v| v.checked_sub(1))
        .and_then(|i| choices.get(i).map(|(t, _)| Some(t.clone())))
        .ok_or_else(|| io::Error::other("no radio selected"))
}

// The tray starts this small, unprivileged parent in a new terminal.
// Keep the result visible even if the normal command execs sudo, fails
// early, or handles Ctrl-C while restoring the radio.
fn from_tray(report_only: bool) -> io::Result<()> {
    let _interrupt = crate::stop_signals()?;
    let result = (|| {
        let home = std::env::home_dir()
            .filter(|p| p.is_absolute())
            .ok_or_else(|| io::Error::other("cannot find your home directory"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command.args(["wifi", "diagnose"]);
        if report_only {
            command.arg("--report-only");
        }
        command.current_dir(home).status()
    })();
    if let Err(e) = &result {
        eprintln!("Could not start diagnostics ({e}). Run xax wifi diagnose manually.");
    }
    if io::stdin().is_terminal() {
        answer("Press Enter to close this window.", None)?;
    }
    result.map(drop)
}

const CALIBRATE_HELP: &str = "Usage: xax wifi calibrate INTERFACE [--output FILE]

Compare settings on a generic computer Wi-Fi card with one controller.
Use a terminal. Active tests require administrator access and may interrupt
Wi-Fi. Keep another connection available. Xbox receivers and cards with
pinned settings are excluded. Choose a saved controller or first pairing.
Pairing saves a bond even if you decline to remember the settings.

For host replies, move the sticks for up to 32 seconds to compare empty
reply intervals and gameplay rates. Reconnect the same controller before
choosing whether to save. Driver-managed replies keep their own timing.
A private JSONL report stays on this computer. Use xax wifi replay FILE.";

#[derive(Clone, Copy, PartialEq)]
enum Guide {
    Report,
    Diagnose,
    Calibrate,
}

pub(super) fn command(args: &[String], calibrate: bool) -> io::Result<()> {
    let help = if calibrate { CALIBRATE_HELP } else { HELP };
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, help);
    if !calibrate
        && let [arg, rest @ ..] = args
        && arg == "--from-tray"
    {
        return match rest {
            [] => from_tray(false),
            [flag] if flag == "--report-only" => from_tray(true),
            _ => Err(invalid()),
        };
    }
    if matches!(args,[arg] if matches!(arg.as_str(),"-h"|"--help")) {
        println!("{help}");
        return Ok(());
    }
    let (mut target, mut report, mut output) = (None, false, None::<PathBuf>);
    let mut capture = false;
    let mut observer = None;
    let mut channel = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            _ if calibrate && arg.starts_with('-') && arg != "--output" => return Err(invalid()),
            "--report-only" if !report && !capture && observer.is_none() => report = true,
            "--capture" if !capture && !report => capture = true,
            "--observer" if !report && observer.is_none() => {
                observer = Some(
                    args.next()
                        .filter(|v| interface::valid_name(v))
                        .ok_or_else(invalid)?
                        .as_str(),
                );
            }
            "--channel" if channel.is_none() => {
                channel = Some(
                    args.next()
                        .and_then(|s| s.parse::<u8>().ok())
                        .filter(|ch| interface::CHANNELS.contains(ch))
                        .ok_or_else(invalid)?,
                );
            }
            "--port" if target.is_none() => {
                let port = args
                    .next()
                    .filter(|v| {
                        interface::valid_name(v)
                            && v.split_once('-').is_some_and(|(bus, path)| {
                                std::iter::once(bus)
                                    .chain(path.split('.'))
                                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                            })
                    })
                    .ok_or_else(invalid)?;
                target = Some(Target::Receiver(port.clone()));
            }
            "--output" if output.is_none() => {
                output = Some(
                    args.next()
                        .filter(|s| !s.is_empty() && !s.starts_with('-'))
                        .ok_or_else(invalid)?
                        .into(),
                )
            }
            n if target.is_none() && interface::valid_name(n) => {
                target = Some(Target::Card(n.to_owned()))
            }
            _ => return Err(invalid()),
        }
    }
    if channel.is_some()
        && (!matches!(target, Some(Target::Receiver(_))) || observer.is_some() || report)
    {
        return Err(invalid());
    }
    capture |= observer.is_some();
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    if calibrate {
        if target.is_none() {
            return Err(invalid());
        }
        if !interactive {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Wi-Fi calibration requires an interactive terminal",
            ));
        }
    }
    let target = choose(target, interactive)?;
    if calibrate && !matches!(target, Some(Target::Card(_))) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Xbox receivers use their measured settings. Use xax wifi diagnose to test a receiver",
        ));
    }
    let title = if calibrate {
        "Xax Wi-Fi calibration"
    } else {
        "Xax Wi-Fi diagnostics"
    };
    if capture && !interactive {
        println!("  Capture requires an interactive terminal. Collecting a read-only report.");
    }
    report |= !interactive;
    if let Some(t) = &target
        && !report
        && !nix::unistd::Uid::effective().is_root()
    {
        let n = t.label();
        ui::section(title);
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
                .args(["wifi", if calibrate { "calibrate" } else { "diagnose" }]);
            match t {
                Target::Card(name) => cmd.arg(name),
                Target::Receiver(port) => cmd.args(["--port", port]),
            };
            if let Some(ch) = channel {
                cmd.arg("--channel").arg(ch.to_string());
            }
            if capture {
                cmd.arg("--capture");
            }
            if let Some(name) = observer {
                cmd.args(["--observer", name]);
            }
            if let Some(path) = &output {
                cmd.arg("--output").arg(path);
            }
            let error = cmd.exec();
            eprintln!("Cannot start sudo ({error}). Collecting a read-only report.");
        }
        report = true;
    }
    let path = if let Some(path) = output {
        path
    } else {
        // Keep the wall clock out of filenames shared with the report.
        let mut id = [0u8; 8];
        openssl::rand::rand_bytes(&mut id)?;
        format!("xax-diagnostic-{}.jsonl", crate::hex(&id)).into()
    };
    let mut log = Log::create(&path)?;
    ui::section(title);
    println!("  Saving one local report to {}", path.display());
    let stop = crate::stop_signals()?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    let result = match target {
        Some(target) => guide(
            &mut log,
            target,
            if report {
                Guide::Report
            } else if calibrate {
                Guide::Calibrate
            } else {
                Guide::Diagnose
            },
            &stop,
            capture && !report,
            observer.filter(|_| !report),
            channel.filter(|_| !report),
        ),
        None => log
            .check(Step::Discovery, Grade::Fail, Reason::NoCard)
            .and_then(|_| {
                Err(io::Error::other(
                    "no computer Wi-Fi card or Xbox receiver found",
                ))
            }),
    };
    log.finish(stop.load(Ordering::Relaxed))?;
    if let Some(trace) = &log.trace {
        println!(
            "  Optional wireless capture  {}",
            std::path::absolute(&trace.path)?.display()
        );
    }
    ui::action(
        if calibrate {
            "Review the local report with xax wifi replay"
        } else {
            "Attach this file to your Xax issue"
        },
        &format!(
            "{}\nReview the report and optional capture before sharing. Terminal output can contain private details.\nNothing was uploaded.",
            std::path::absolute(&path)?.display()
        ),
    );
    result
}

fn guide(
    log: &mut Log,
    target: Target,
    guide: Guide,
    stop: &std::sync::Arc<AtomicBool>,
    mut capture: bool,
    observer: Option<&str>,
    channel: Option<u8>,
) -> io::Result<()> {
    let report = guide == Guide::Report;
    let calibrate = guide == Guide::Calibrate;
    let (name, adapter, receiver_index) = match target {
        Target::Card(name) => (name, None, None),
        Target::Receiver(port) => {
            let adapter = log.checked(Step::Discovery, crate::find(&port))?;
            let station = adapter.station();
            let live = status::read(&port).ok();
            let info = receiver::Receiver::inspect(&adapter, &station, live.as_ref());
            info.show();
            log.add(Evidence::Receiver { info })?;
            if let Some(card) = observer {
                return observer::run(log, &port, card, stop);
            }
            if live.is_some_and(|s| s.transport == Some(status::Transport::DirectUsb)) {
                if channel.is_some() {
                    return log.checked(Step::Planning, Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "--channel requires the receiver's mt76x2u driver. Direct USB controls its own channel",
                    )));
                }
                if capture
                    || (!report
                        && matches!(
                            answer(
                                "Observe this running session for up to 60 seconds? A second Wi-Fi card is optional. [y/N]",
                                Some(stop)
                            )?
                            .as_str(),
                            "y" | "yes"
                        ))
                {
                    return observer::choose(log, &port, stop);
                }
                return log.check(Step::Beacon, Grade::Skipped, Reason::ReadOnly);
            }
            let (name, index) = match station {
                Ok(s) => s,
                Err(e) => {
                    println!("  {e}");
                    let reason = if e.kind() == io::ErrorKind::NetworkDown {
                        Reason::Blocked
                    } else {
                        Reason::Unavailable
                    };
                    log.check(Step::Station, Grade::Fail, reason)?;
                    return log.check(Step::Beacon, Grade::Skipped, reason);
                }
            };
            (name, Some(adapter), Some(index))
        }
    };
    let name = name.as_str();
    let mut fixture = log.checked(
        Step::Discovery,
        interface::fixture::capture(name, receiver_index),
    )?;
    if receiver_index.is_none() {
        let timings = super::profiles::Export::collect(name, fixture.tx);
        timings.describe();
        fixture.report["timing_profiles"] = serde_json::to_value(timings)?;
    }
    let selected = fixture.selection();
    println!(
        "  Card {name}  |  Driver {}",
        fixture.report["driver"].as_str().unwrap_or("unknown")
    );
    let policy = fixture.policy();
    let tx = fixture.tx;
    let channel_available = channel.is_none_or(|ch| fixture.channels.contains(&ch));
    log.add(Evidence::Card {
        fixture: Box::new(fixture),
        selected,
    })?;
    log.check(Step::Discovery, Grade::Pass, Reason::Complete)?;
    if let Some(card) = observer {
        return observer::run(log, &format!("wifi:{name}"), card, stop);
    }
    if !channel_available {
        return log.checked(
            Step::Planning,
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the requested channel is unavailable on this receiver",
            )),
        );
    }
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
    if calibrate && (!policy.adapt.timing || !selected.adaptive_setup) {
        println!("  This card uses measured settings. No calibration or radio changes.");
        return log.check(Step::Beacon, Grade::Skipped, Reason::Ineligible);
    }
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
    if adapter.is_none()
        && crate::watch::dongle_present(&log.checked(Step::Discovery, usb::adapters())?)
    {
        println!("Unplug Xbox receivers before active testing.");
        return log.check(Step::Beacon, Grade::Skipped, Reason::Dongle);
    }
    let path = Path::new("/sys/class/net").join(name);
    let link = log.checked(Step::Station, interface::link(&path))?;
    let mode = match link {
        interface::Link::Blocked => {
            return log.check(Step::Beacon, Grade::Skipped, Reason::Blocked);
        }
        interface::Link::Connected if adapter.is_some() => {
            println!(
                "  Receiver station is already connected. Check its network manager settings."
            );
            return log.check(Step::Station, Grade::Fail, Reason::Busy);
        }
        interface::Link::Disconnected if let Some(ifindex) = receiver_index => Mode::Receiver {
            ifindex,
            resume: None,
        },
        interface::Link::Connected => Mode::Share,
        interface::Link::Disconnected => Mode::Dedicated(None),
    };
    if adapter.is_some() {
        println!("  This test uses the selected receiver and its own controller profile.");
    } else if mode == Mode::Share {
        println!(
            "  Shared mode can interrupt Wi-Fi even after Xax exits.\n  Keep another way to reach this computer. Xax may move to\n  5 GHz temporarily and check the local gateway."
        );
    } else {
        println!(
            "  Dedicated mode uses the disconnected card. Xax may pause\n  automatic connections and temporarily lower the idle station."
        );
    }
    let saved = log.checked(
        Step::Profile,
        (|| {
            let dir = Bonds::state_dir()?;
            if let Some(adapter) = &adapter {
                receiver::validate(adapter, name, interface::index(&path)?)?;
                let permanent = std::fs::read_to_string(path.join("phy80211/macaddress"))?;
                let mac = interface::receiver_address(permanent.trim())?;
                Ok(dir.join(crate::hex(&mac)).try_exists()?
                    && !Bonds::load(&dir, mac)?.paired().is_empty())
            } else {
                saved::has_saved(&dir)
            }
        })(),
    )?;
    println!("  Xax may pause its idle Wi-Fi service and pulse enabled motors.");
    ui::section("Choose a test");
    if saved {
        println!("  [1]  Test a saved controller");
    } else {
        println!("  No saved controllers. Choose 2 for first pairing.\n");
    }
    println!(
        "  [2]  Pair and test a controller\n       Saves the pairing and may replace an existing association."
    );
    if !calibrate {
        println!("  [3]  Test the radio only");
        println!(
            "  [c]  Toggle a wireless capture. Only frame headers are saved, with addresses replaced."
        );
    }
    println!("  [Enter]  Finish with a read-only report");
    let prompt = if calibrate {
        "Choose a controller test."
    } else if saved {
        "Select a test [1/2/3/c]."
    } else {
        "Select a test [2/3/c]."
    };
    let goal = loop {
        if !calibrate {
            println!(
                "  Wireless capture is {}.",
                if capture { "on" } else { "off" }
            );
        }
        match answer(prompt, Some(stop))?.as_str() {
            "c" if !calibrate => capture = !capture,
            "1" if saved => break Goal::Saved,
            "2" => break Goal::Pair,
            "3" if !calibrate => break Goal::Radio,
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
    if capture {
        if adapter.is_some() && goal != Goal::Radio {
            println!(
                "  Receiver capture compares both permitted bands, with up to two connections on each. Use the same controller."
            );
        }
        match observer::select(log, Some(name), channel, false, stop)? {
            observer::Choice::Observer(c) => log.dual(c, stop)?,
            observer::Choice::Local => log.enable_capture()?,
            observer::Choice::Cancel => {
                return log.check(Step::Consent, Grade::Skipped, Reason::Declined);
            }
        }
        let port = adapter
            .as_ref()
            .map_or_else(|| format!("wifi:{name}"), |a| a.port.clone());
        log.watch(&port)?;
    }
    log.add(Evidence::Requested {
        goal,
        shared: mode == Mode::Share,
    })?;
    let mut suite = log.checked(
        Step::Station,
        suite::Suite::new(name, mode, adapter.as_ref(), stop, policy, tx, selected),
    )?;
    suite.calibrate = calibrate;
    suite.run(log, goal, channel)
}

#[cfg(test)]
pub(super) mod tests;
