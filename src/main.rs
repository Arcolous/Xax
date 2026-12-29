// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

mod accessory;
mod attestation;
mod audio;
mod battery;
mod bonds;
mod control_socket;
mod controls;
mod device_name;
mod firmware;
mod gamepad;
mod gip;
mod hid;
mod logind;
mod metadata;
mod power;
mod radio;
mod registers;
mod security;
mod session;
mod status;
mod tray;
mod trigger_test;
mod trust;
mod uinput_ff;
mod usb;
mod watch;
mod wheel;
mod wire;

use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::{
    env,
    fs::OpenOptions,
    io,
    path::Path,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

const VERSION: &str = env!("XAX_VERSION");

const USAGE: &str = "Xax — Linux Xbox Wireless Adapter driver

  xax --version
  xax probe
  xax paired [--port PORT]
  xax pair [--wait|--stop] [--port PORT]
  xax approve REQUEST [--port PORT]
  xax deny REQUEST [--port PORT]
  xax chatpad SLOT|DEVICE_ID on|off [--port PORT]
  xax unpair SLOT|DEVICE_ID [--port PORT]
  xax rename SLOT|DEVICE_ID NAME|--clear [--port PORT]
  xax identify SLOT|DEVICE_ID [--port PORT]
  xax test-rumble SLOT|DEVICE_ID [--port PORT]
  xax power-off SLOT|DEVICE_ID [--port PORT]
  xax keep-awake SLOT|DEVICE_ID on|off [--port PORT]
  xax rumble on|off [--port wifi:INTERFACE]
  xax rumble SLOT|DEVICE_ID on|off [--port PORT]
  xax status [SLOT] [--port PORT] [--watch] [--json]
  xax tray [show|hide|status]
  xax run [PORT] [--no-native-wake | --usb-firmware FILE [--takeover]]
  xax run wifi:INTERFACE
  xax wifi [status | on [INTERFACE] | off]
  xax wifi mode [shared | dedicated]
  xax wifi diagnose [INTERFACE | --port PORT [--channel N]] [--output FILE]
                         [--report-only | --capture | --observer INTERFACE]
  xax wifi calibrate INTERFACE [--output FILE]
  xax wifi replay FILE [--verbose | --compare OTHER]
  xax wifi probe|report|test-radio|test-wake|run INTERFACE [OPTIONS]
  xax serve SYSFS_DEVICE [--no-native-wake] [--direct-usb PID...]
  xax control PID.SLOT.INDEX capabilities|serial|telemetry|full-power|reset
  xax control PID.SLOT.INDEX vendor [HEX_TYPE]
  xax control PID.SLOT.INDEX leds|led|mixer|force|power|wheel|angle|buttons [ARGS...]
  xax test-triggers PORT [--usb-firmware FILE [--takeover]]
  xax test-triggers [--port wifi:INTERFACE]

Getting started
  Plug in an Xbox Wireless Adapter or run xax wifi for card setup.
  Controller commands prefer USB. Without a receiver they use the enabled card.
  Turn on a paired controller, or run xax pair --wait and hold the controller’s
  pairing button until the Xbox light flashes rapidly.

Common tasks
  xax status --watch   Follow connections and battery levels
  xax tray show        Restore the desktop tray icon
  xax paired           List saved controllers and their slot numbers
  xax identify 1       Find the controller in slot 1 by its light or rumble
  xax probe            Find adapter ports to use with --port
  xax wifi             See how to use your computer’s Wi-Fi card";

fn set_nonblocking(file: &impl std::os::fd::AsFd) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};

    let flags = OFlag::from_bits_retain(fcntl(file, FcntlArg::F_GETFL)?);
    fcntl(file, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

fn probe() -> io::Result<()> {
    let adapters = usb::adapters()?;
    if let Some(port) = session::wifi::automatic_port(&adapters)? {
        println!("{port}   Xbox Wireless over Wi-Fi (experimental)");
        match status::read(&port) {
            Ok(status::Snapshot {
                wifi_service: Some(state),
                ..
            }) => println!("  {state}"),
            Ok(view) => {
                if let Some(channel) = view.channel {
                    println!("  Channel {channel}");
                }
                println!("  {} connected. Pair with xax pair --wait.", view.connected);
            }
            Err(e) => println!("  Status unavailable ({e}). Check xax wifi status."),
        }
    } else if adapters.is_empty() {
        println!("No supported Xbox Wireless Adapter detected.");
    }
    for a in adapters {
        println!(
            "{}   {}   045e:{}   {}   driver {}",
            a.port,
            a.name(),
            a.pid,
            a.node.display(),
            a.driver.as_deref().unwrap_or("unbound")
        );
        let policy = match power::wake_policy(&a.sysfs()) {
            Ok(Some(true)) => "enabled",
            Ok(Some(false)) => "disabled",
            Ok(None) => "unavailable",
            Err(_) => "unknown",
        };
        println!("  USB wake policy {policy}");
        if a.driver.as_deref() == Some("usbfs") {
            println!("  USB interface claimed by userspace");
        } else if a.integrated() && a.driver.is_none() {
            println!("  Integrated receiver awaiting driver setup");
        } else {
            match a.station() {
                Ok((name, ifindex)) => {
                    println!("  Linux Wi-Fi interface {name}");
                    let wake = if radio::handoff::supported(&a) {
                        "supported"
                    } else {
                        "unsupported"
                    };
                    println!("  Native controller wake {wake}");
                    match session::wifi::receiver_wake(ifindex) {
                        Ok(state) => println!("  Driver WoWLAN {state}"),
                        Err(e) => println!("  Driver WoWLAN unknown ({e})"),
                    }
                }
                Err(e) => println!("  Wi-Fi unavailable: {e}"),
            }
        }
    }
    Ok(())
}
fn find(port: &str) -> io::Result<usb::Adapter> {
    usb::adapters()?
        .into_iter()
        .find(|a| a.port == port)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no Xbox Wireless Adapter at {port}; see xax probe"),
            )
        })
}
enum Backend {
    Wifi {
        native_wake: bool,
    },
    Direct {
        image: firmware::Image,
        takeover: bool,
    },
}

impl Backend {
    fn parse(args: &[String]) -> io::Result<Self> {
        match args {
            [] => Ok(Self::Wifi { native_wake: true }),
            [flag] if flag == "--no-native-wake" => Ok(Self::Wifi { native_wake: false }),
            [flag, file, rest @ ..]
                if flag == "--usb-firmware"
                    && !file.is_empty()
                    && !file.starts_with('-')
                    && (rest.is_empty() || matches!(rest, [o] if o == "--takeover")) =>
            {
                Ok(Self::Direct {
                    image: firmware::Image::read(Path::new(file))?,
                    takeover: !rest.is_empty(),
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected --usb-firmware FILE [--takeover] for direct USB",
            )),
        }
    }

    // The systemd unit lists only the product IDs explicitly provisioned
    // at installation. A leftover file cannot select a transport.
    fn installed(pid: &str, args: &[String]) -> io::Result<Self> {
        let (native_wake, args) = match args {
            [flag, rest @ ..] if flag == "--no-native-wake" => (false, rest),
            _ => (true, args),
        };
        match args {
            [] => Ok(Self::Wifi { native_wake }),
            [flag, ids @ ..]
                if flag == "--direct-usb"
                    && !ids.is_empty()
                    && ids
                        .iter()
                        .all(|s| matches!(s.as_str(), "02e6" | "02fe" | "02f9" | "091e")) =>
            {
                if !ids.iter().any(|s| s == pid) {
                    return Ok(Self::Wifi { native_wake });
                }
                let file = format!("/var/lib/xax/usb-{pid}.bin");
                Ok(Self::Direct {
                    image: firmware::Image::read(Path::new(&file))?,
                    takeover: true,
                })
            }
            _ => Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
        }
    }
}

fn run(args: &[String]) -> io::Result<()> {
    if let Some(port) = args.first()
        && let Some(name) = port.strip_prefix("wifi:")
    {
        if args.len() != 1 || !session::wifi::port(port) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Usage: xax run wifi:INTERFACE",
            ));
        }
        return session::wifi::command(&["run".into(), name.into(), "--auto".into()]);
    }
    let (port, opts) = match args {
        [port, opts @ ..] if !port.starts_with('-') && !port.is_empty() => {
            (Some(port.as_str()), opts)
        }
        _ => (None, args),
    };
    let backend = Backend::parse(opts)?;
    let stop = stop_signals()?;
    watch::run(watch::Target::Usb(port), &stop, |adapter| {
        serve(adapter, &backend, false, &stop)
    })
}

fn serve_device(path: &str, args: &[String]) -> io::Result<()> {
    let stop = stop_signals()?;
    let path = std::fs::canonicalize(path)?;
    let adapter = usb::adapter_at(&path)?
        .filter(|a| a.sysfs().canonicalize().is_ok_and(|real| real == path))
        .ok_or_else(|| {
            io::Error::other(format!(
                "{} is not a supported Xbox adapter",
                path.display()
            ))
        })?;
    let backend = Backend::installed(&adapter.pid, args)?;
    serve(adapter, &backend, false, &stop)
}

fn stop_signals() -> io::Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM] {
        flag::register(sig, stop.clone())?;
    }
    Ok(stop)
}
// Keep the same USB claim across a recovery reset. session::run joins both
// endpoint readers and drops all client keys before it returns.
fn run_claimed<'a>(
    device: &'a dyn usb::Transfers,
    adapter: &usb::Adapter,
    image: &[u8],
    stop: &AtomicBool,
    test_triggers: bool,
    mut sleep_requested: impl FnMut() -> bool,
) -> io::Result<Option<radio::Radio<'a>>> {
    // Recovery keeps this claim, so only the first boot displaced a driver.
    let mut previous_driver = adapter.driver.as_deref();
    loop {
        let mut radio =
            radio::Radio::init(device, &adapter.pid, previous_driver.take(), image, stop)?;
        let _reservation = control_socket::reserve(radio.mac).inspect_err(|_| {
            let _ = radio.shutdown();
        })?;
        let bonds = bonds::Bonds::open(radio.mac)?;
        match session::run(
            device,
            &mut radio,
            bonds,
            stop,
            test_triggers,
            Some(&adapter.port),
            &mut sleep_requested,
        ) {
            Ok(session::SessionEnd::Stopped) => {
                radio.shutdown()?;
                return Ok(None);
            }
            Ok(session::SessionEnd::Suspend) => return Ok(Some(radio)),
            Ok(session::SessionEnd::Reset) => {
                if stop.load(Ordering::Relaxed) {
                    radio.shutdown()?;
                    return Ok(None);
                }
                if sleep_requested() {
                    return Ok(Some(radio));
                }
                eprintln!(
                    "Controller reconnect failed after encryption timeout. Resetting USB device."
                );
                device.reset()?;
            }
            Err(e) => {
                if !usb::disconnected(&e) {
                    let _ = radio.shutdown();
                }
                return Err(e);
            }
        }
    }
}

fn check_inputs() -> io::Result<()> {
    trust::issuers()?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .map_err(|e| io::Error::new(e.kind(), format!("open /dev/uinput: {e}")))?;
    Ok(())
}

// The active lock pins the original USB device directory, even if another
// receiver has already appeared on the same port. A missing monitor alone
// must still fail the unit so systemd can recover a live receiver.
fn receiver_removed(error: &io::Error, active: &std::fs::File, sysfs: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    if !session::wifi::receiver_offline(error) {
        return false;
    }
    let Ok(original) = active.metadata() else {
        return false;
    };
    // Driver teardown can precede removal of the parent USB device.
    for attempt in 0..=10 {
        if attempt != 0 {
            thread::sleep(Duration::from_millis(20));
        }
        match sysfs.metadata() {
            Ok(current) if (current.dev(), current.ino()) == (original.dev(), original.ino()) => {}
            Ok(_) => return true,
            Err(e) => return e.kind() == io::ErrorKind::NotFound,
        }
    }
    false
}

fn serve(
    mut adapter: usb::Adapter,
    backend: &Backend,
    test_triggers: bool,
    stop: &AtomicBool,
) -> io::Result<()> {
    let direct = match backend {
        Backend::Direct { image, takeover } => Some((image.for_adapter(&adapter.pid)?, *takeover)),
        Backend::Wifi { .. } => None,
    };
    check_inputs()?;
    let marker = Path::new(power::SLEEP);
    let mut cold_retry = test_triggers;
    let mut resume_channel = None;
    let mut startup = !test_triggers;
    loop {
        let sysfs = adapter.sysfs();
        let Some(active) = power::active_lock(&sysfs, marker, stop)? else {
            return Ok(());
        };
        let Some((image, takeover)) = direct else {
            // Resolve only after the sleep barrier. The driver and phy can
            // change over resume, but never follow a replacement device here.
            let current = if startup {
                startup = false;
                adapter.recover_driver()?
            } else {
                adapter.wifi_device()?
            };
            // systemd-rfkill may restore a saved block between the station
            // check and bringing up the monitor. Re-enter the same port's
            // wait loop only when that block is actually present.
            let wake = (matches!(backend, Backend::Wifi { native_wake: true })
                && !test_triggers
                && radio::handoff::supported(&current))
            .then_some(&active);
            match session::wifi::receiver(&current, test_triggers, stop, resume_channel, wake) {
                Ok(channel) => resume_channel = channel,
                Err(e) if !test_triggers && receiver_removed(&e, &active, &sysfs) => return Ok(()),
                Err(_) if current.radio_block().is_some() => {}
                Err(e) => return Err(e),
            }
            if marker.is_dir() {
                println!(
                    "Adapter {} ready for suspend (Xbox wireless wake not armed)",
                    current.port
                );
            }
            drop(active);
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            continue;
        };
        let device = usb::Usb::open(&adapter, takeover)?;
        println!(
            "Claimed {} on {} (045e:{}), initializing radio",
            adapter.name(),
            adapter.port,
            adapter.pid
        );
        match run_claimed(&device, &adapter, image, stop, test_triggers, || {
            marker.is_dir()
        }) {
            Ok(None) => return Ok(()),
            Ok(Some(radio)) => {
                if !power::await_resume(&radio, active, &sysfs, marker, stop)? {
                    return Ok(());
                }
                drop(device);
                let resumed = find(&adapter.port)?;
                if resumed.pid != adapter.pid {
                    return Err(io::Error::other("adapter model changed during suspend"));
                }
                adapter = resumed;
                println!("Resuming adapter on {}", adapter.port);
            }
            Err(_) if stop.load(Ordering::Relaxed) => return Ok(()),
            Err(e) if cold_retry && usb::disconnected(&e) => {
                cold_retry = false;
                // Some cold adapters re-enumerate when firmware starts.
                drop(device);
                let pid = adapter.pid.clone();
                let mut replacement = None;
                for _ in 0..50 {
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    thread::sleep(Duration::from_millis(100));
                    if let Ok(a) = find(&adapter.port)
                        && a.pid == pid
                        && a.node != adapter.node
                    {
                        replacement = Some(a);
                        break;
                    }
                }
                adapter = replacement.ok_or(e)?;
            }
            Err(e) if !test_triggers && receiver_removed(&e, &active, &sysfs) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

fn wifi_command(port: &str, request: &str) -> io::Result<()> {
    control_socket::command(control_socket::adapter(port)?, request).map_err(|e| {
        if e.kind() == io::ErrorKind::ConnectionRefused {
            io::Error::other(format!(
                "no active Wi-Fi session on {port}. Check xax wifi status"
            ))
        } else {
            e
        }
    })
}

fn test_triggers(args: &[String]) -> io::Result<()> {
    const HELP: &str = "Usage: xax test-triggers PORT [--usb-firmware FILE [--takeover]]
       xax test-triggers [--port wifi:INTERFACE]

With Wi-Fi, tap A on the controller to test in the running session.
With USB, stop the adapter service first and specify its port from xax probe.";
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, HELP);
    match args {
        [flag] if matches!(flag.as_str(), "--help" | "-h") => {
            println!("{HELP}");
            Ok(())
        }
        [] => {
            let port = session::wifi::automatic_port(&usb::adapters()?)?.ok_or_else(invalid)?;
            wifi_command(&port, "test-triggers")
        }
        [port] if session::wifi::port(port) => wifi_command(port, "test-triggers"),
        [flag, port] if flag == "--port" && session::wifi::port(port) => {
            wifi_command(port, "test-triggers")
        }
        [port, opts @ ..] if !port.starts_with('-') && !port.starts_with("wifi:") => {
            Backend::parse(opts)
                .and_then(|backend| serve(find(port)?, &backend, true, stop_signals()?.as_ref()))
        }
        _ => Err(invalid()),
    }
}

fn adapter_command(args: &[String]) -> io::Result<()> {
    let usage = match args[0].as_str() {
        "approve" => {
            "Usage: xax approve REQUEST [--port PORT]\n\nUse the one-time request from xax status. Approving a Chatpad allows typing."
        }
        "deny" => {
            "Usage: xax deny REQUEST [--port PORT]\n\nUse the one-time request from xax status."
        }
        "chatpad" => {
            "Usage: xax chatpad SLOT|DEVICE_ID on|off [--port PORT]\n\nAllow or block keyboard input on a user-approved device."
        }
        "rename" => {
            r#"Usage: xax rename SLOT|DEVICE_ID NAME [--port PORT]
       xax rename SLOT|DEVICE_ID --clear [--port PORT]

Example: xax rename 1 "Living Room""#
        }
        "rumble" => {
            "Usage: xax rumble on|off [--port wifi:INTERFACE]
       xax rumble SLOT|DEVICE_ID on|off [--port PORT]

Global off mutes all adapters without changing device preferences."
        }
        "identify" => "Usage: xax identify SLOT|DEVICE_ID [--port PORT]",
        "test-rumble" => "Usage: xax test-rumble SLOT|DEVICE_ID [--port PORT]",
        "power-off" => {
            "Usage: xax power-off SLOT|DEVICE_ID [--port PORT]\n\nAsk one connected gamepad to turn off and keep its pairing."
        }
        "keep-awake" => {
            "Usage: xax keep-awake SLOT|DEVICE_ID on|off [--port PORT]\n\nKeep this controller awake during accessory use. On by default.\nTurning this off restores normal controller sleep during playback and recording."
        }
        "unpair" => "Usage: xax unpair SLOT|DEVICE_ID [--port PORT]",
        "paired" => "Usage: xax paired [--port PORT]",
        _ => {
            "Usage: xax pair [--wait|--stop] [--port PORT]\n\n--wait reports the connected device and slot. --stop cancels pairing."
        }
    };
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{usage}");
        return Ok(());
    }
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, usage);
    let (request, port) = match args {
        [request @ .., flag, port] if flag == "--port" => {
            if port.is_empty() || port.starts_with('-') {
                return Err(invalid());
            }
            (request, Some(port))
        }
        _ => (args, None),
    };
    match request {
        [cmd, code]
            if matches!(cmd.as_str(), "approve" | "deny")
                && code.len() == 16
                && code.bytes().all(|c| c.is_ascii_hexdigit()) => {}
        [cmd] if matches!(cmd.as_str(), "pair" | "paired") => {}
        [cmd, option] if cmd == "pair" && matches!(option.as_str(), "--wait" | "--stop") => {}
        [cmd, state] if cmd == "rumble" && matches!(state.as_str(), "on" | "off") => {
            if let Some(port) = port {
                if !session::wifi::port(port) {
                    return Err(invalid());
                }
                return wifi_command(port, &request.join(" "));
            }
            if nix::unistd::Uid::effective().is_root() {
                bonds::Bonds::set_offline_rumble(state == "on")?;
                println!("Global rumble {state}.");
                return Ok(());
            }
            // All adapters owned by the driver share the same switch. Only
            // skip a port when no listener accepted the connection.
            let request = request.join(" ");
            let adapters = usb::adapters()?;
            if let Some(port) = session::wifi::automatic_port(&adapters)? {
                return wifi_command(&port, &request);
            }
            for adapter in adapters {
                match control_socket::command(control_socket::adapter(&adapter.port)?, &request) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => continue,
                    result => return result,
                }
            }
            return Err(io::Error::other(format!(
                "no running Xax adapter. To change the system setting offline, use sudo xax rumble {state}"
            )));
        }
        [cmd, id, state]
            if matches!(cmd.as_str(), "rumble" | "chatpad" | "keep-awake")
                && session::DeviceTarget::parse(id).is_some()
                && matches!(state.as_str(), "on" | "off") => {}
        [cmd, id, name]
            if cmd == "rename"
                && (name == "--clear" || !name.starts_with('-'))
                && session::DeviceTarget::parse(id).is_some() =>
        {
            bonds::validate_name(name)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        [cmd, id]
            if matches!(
                cmd.as_str(),
                "unpair" | "identify" | "test-rumble" | "power-off"
            ) && session::DeviceTarget::parse(id).is_some() => {}
        _ => return Err(invalid()),
    }
    if let Some(port) = port.filter(|p| session::wifi::port(p)) {
        return wifi_command(port, &request.join(" "));
    }
    let adapter = if let Some(port) = port {
        find(port)?
    } else {
        let adapters = usb::adapters()?;
        if let Some(port) = session::wifi::automatic_port(&adapters)? {
            return wifi_command(&port, &request.join(" "));
        }
        let mut adapters = adapters.into_iter();
        let first = adapters
            .next()
            .ok_or_else(|| io::Error::other("no Xbox Wireless Adapter detected"))?;
        if adapters.next().is_some() {
            return Err(io::Error::other(
                "multiple adapters, specify --port PORT from xax probe",
            ));
        }
        first
    };
    control_socket::command(control_socket::adapter(&adapter.port)?, &request.join(" ")).map_err(
        |e| {
            if e.kind() == io::ErrorKind::ConnectionRefused {
                if let Some(blocked) = adapter.radio_block() {
                    return blocked;
                }
                io::Error::other(format!(
                    "no adapter controls on {}. Check that the updated Xax driver is running",
                    adapter.port
                ))
            } else {
                e
            }
        },
    )
}

fn main() -> ExitCode {
    let Ok(args) = env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("xax: arguments must be valid UTF-8");
        return ExitCode::from(2);
    };
    let result = match args.as_slice() {
        args if args.is_empty() || matches!(args, [s] if matches!(s.as_str(), "-h" | "--help")) => {
            println!("{USAGE}");
            Ok(())
        }
        [flag] if matches!(flag.as_str(), "--version" | "-V") => {
            println!("xax {VERSION}");
            Ok(())
        }
        [s, id, args @ ..] if s == "control" && !args.is_empty() => control_socket::accessory(id)
            .and_then(|addr| control_socket::command(addr, &args.join(" "))),
        [s, ..]
            if matches!(
                s.as_str(),
                "pair"
                    | "paired"
                    | "rename"
                    | "unpair"
                    | "rumble"
                    | "identify"
                    | "test-rumble"
                    | "power-off"
                    | "keep-awake"
                    | "approve"
                    | "deny"
                    | "chatpad"
            ) =>
        {
            adapter_command(&args)
        }
        [s, args @ ..] if s == "status" => {
            const STATUS_USAGE: &str = "Usage: xax status [SLOT] [--port PORT] [--watch] [--json]\nSelect a slot (1–16) to see connection health history, channel changes,\ninput timing and USB errors.";
            if let [arg] = args
                && matches!(arg.as_str(), "-h" | "--help")
            {
                println!("{STATUS_USAGE}");
                return ExitCode::SUCCESS;
            }
            let Some(options) = status::Options::parse(args.iter().map(String::as_str)) else {
                eprintln!("{STATUS_USAGE}");
                return ExitCode::from(2);
            };
            options.run()
        }
        [s, args @ ..] if s == "wifi" => {
            if matches!(args, [cmd, ..] if cmd == "replay") {
                // Treat an early exit from head or a pager like a Unix filter.
                // Only offline replay may exit this way. Live diagnostics must
                // always get a chance to release radios and restore Wi-Fi.
                // SAFETY: single-threaded CLI startup, no user signal handler.
                use nix::libc::{SIG_DFL, SIG_ERR, SIGPIPE, signal};
                if unsafe { signal(SIGPIPE, SIG_DFL) } == SIG_ERR {
                    return exit_status(Err(io::Error::last_os_error()));
                }
            }
            session::wifi::command(args)
        }
        [s, args @ ..] if s == "tray" => tray::command(args),
        [s] if s == "probe" => probe(),
        [s] if s == "prepare-sleep" => power::wait_for_adapters(),
        [s] if s == "hold-gamepads" => session::gamepads::hold(),
        [s, path, opts @ ..] if s == "serve" => serve_device(path, opts),
        [s, opts @ ..] if s == "run" => run(opts),
        [s, args @ ..] if s == "test-triggers" => test_triggers(args),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    exit_status(result)
}

fn exit_status(result: io::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("xax: {e}");
            if usb::needs_replug(&e) || session::wifi::reception_stalled(&e) {
                // EX_UNAVAILABLE. Neither service should retry a failed radio.
                ExitCode::from(69)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receiver_removal_requires_both_a_disconnect_and_a_lost_usb_device() -> io::Result<()> {
        use nix::libc::{ENETDOWN, ENODEV, ENXIO, ESHUTDOWN};
        use std::fs;

        let port = env::temp_dir().join(format!("xax-unplug-{}", std::process::id()));
        fs::create_dir(&port)?;
        let active = fs::File::open(&port)?;
        let offline = io::Error::from_raw_os_error(ENODEV);
        // Losing a monitor on the same USB enumeration is a real failure.
        assert!(!receiver_removed(&offline, &active, &port));
        // The control endpoint may report ENODEV before sysfs catches up.
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(10));
                fs::remove_dir(&port).unwrap();
            });
            assert!(receiver_removed(&offline, &active, &port));
        });
        for errno in [ENODEV, ESHUTDOWN, ENXIO, ENETDOWN] {
            assert!(receiver_removed(
                &io::Error::from_raw_os_error(errno),
                &active,
                &port
            ));
        }
        for error in [
            io::Error::other(usb::Replug),
            io::ErrorKind::PermissionDenied.into(),
            io::ErrorKind::NotFound.into(),
            io::ErrorKind::InvalidData.into(),
        ] {
            assert!(!receiver_removed(&error, &active, &port));
        }
        // A fast replug belongs to a new session, even at the same path.
        fs::create_dir(&port)?;
        assert!(receiver_removed(&offline, &active, &port));
        fs::remove_dir(port)
    }

    #[test]
    fn wifi_run_never_accepts_usb_options() {
        for flag in ["--takeover", "--no-native-wake", "--usb-firmware"] {
            let error = run(&["wifi:wl0".into(), flag.into()]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn wifi_trigger_checks_never_accept_usb_options_or_invalid_ports() {
        for args in [
            &["wifi:wl0", "--usb-firmware", "unused"][..],
            &["wifi:wl0", "--takeover"],
            &["--port", "wifi:../wl0"],
            &["wifi:"],
            &["--port", "wifi:wl0", "--no-native-wake"],
        ] {
            let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert_eq!(
                test_triggers(&args).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn local_files_never_select_a_transport_by_presence() {
        assert!(matches!(
            Backend::parse(&[]),
            Ok(Backend::Wifi { native_wake: true })
        ));
        for pid in ["02e6", "02fe", "02f9", "091e"] {
            assert!(matches!(
                Backend::installed(pid, &[]),
                Ok(Backend::Wifi { native_wake: true })
            ));
        }
        let other = ["--direct-usb".into(), "02fe".into(), "091e".into()];
        assert!(matches!(
            Backend::installed("02e6", &other),
            Ok(Backend::Wifi { native_wake: true })
        ));
        for result in [
            Backend::parse(&["--no-native-wake".into()]),
            Backend::installed("02e6", &["--no-native-wake".into()]),
            Backend::installed("02fe", &["--no-native-wake".into()]),
            Backend::installed(
                "02e6",
                &[
                    "--no-native-wake".into(),
                    "--direct-usb".into(),
                    "02fe".into(),
                ],
            ),
        ] {
            assert!(matches!(result, Ok(Backend::Wifi { native_wake: false })));
        }
        for bad in ["", "02e6.bin", "02e6/../02fe", "ffff"] {
            assert!(Backend::installed("02e6", &["--direct-usb".into(), bad.into()]).is_err());
        }
        assert!(Backend::installed("02e6", &["--direct-usb".into()]).is_err());
    }
}
