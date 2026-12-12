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

const USAGE: &str = "Xax — Linux Xbox Wireless Adapter driver

  xax probe
  xax paired [--port PORT]
  xax pair [--wait|--stop] [--port PORT]
  xax unpair SLOT|DEVICE_ID [--port PORT]
  xax rename SLOT|DEVICE_ID NAME|--clear [--port PORT]
  xax identify SLOT|DEVICE_ID [--port PORT]
  xax test-rumble SLOT|DEVICE_ID [--port PORT]
  xax rumble on|off
  xax rumble SLOT|DEVICE_ID on|off [--port PORT]
  xax status [SLOT] [--port PORT] [--watch] [--json]
  xax run [PORT] [--takeover]
  xax serve SYSFS_DEVICE
  xax control PID.SLOT.INDEX leds|led|mixer|force|power [ARGS...]
  xax test-triggers PORT

probe lists supported USB IDs and firmware without claiming a device.

pair --wait reports the device and slot once connected. Use --stop to cancel.
rename sets or clears a nickname shown in paired, status and desktop batteries.
identify flashes the Xbox light and pulses the grips where available.
test-rumble pulses each grip and trigger in turn.
rumble saves the global switch or a paired device’s preference.
status shows live devices. Select a slot for wireless and USB diagnostics.
Use --watch for updates or --json for scripts.

run waits for an adapter and reconnects after unplug until Ctrl-C.

Omit PORT to follow the adapter across ports. Use --takeover to detach
the current kernel driver from the adapter.

serve runs one adapter session with takeover for the systemd device service.";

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
    if adapters.is_empty() {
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
        match firmware::load(&a, false) {
            Ok(image) => println!(
                "  Firmware {} ({} bytes, SHA-256 and section lengths verified)",
                a.firmware().display(),
                image.len()
            ),
            Err(e) => println!("  Firmware unavailable: {e}"),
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
fn run(port: Option<&str>, takeover: bool) -> io::Result<()> {
    let stop = stop_signals()?;
    watch::run(port, &stop, |adapter| {
        serve(adapter, takeover, false, &stop)
    });
    Ok(())
}
fn serve_device(path: &str) -> io::Result<()> {
    let stop = stop_signals()?;
    let adapter = usb::adapter_at(&std::fs::canonicalize(path)?)?
        .ok_or_else(|| io::Error::other(format!("{path} is not a supported Xbox adapter")))?;
    serve(adapter, true, false, &stop)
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

fn serve(
    mut adapter: usb::Adapter,
    takeover: bool,
    test_triggers: bool,
    stop: &AtomicBool,
) -> io::Result<()> {
    let image = firmware::load(&adapter, true)?;
    trust::load()?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/uinput")
        .map_err(|e| io::Error::new(e.kind(), format!("open /dev/uinput: {e}")))?;
    let marker = Path::new(power::SLEEP);
    let mut cold_retry = test_triggers;
    loop {
        let sysfs = adapter.sysfs();
        let Some(active) = power::active_lock(&sysfs, marker, stop)? else {
            return Ok(());
        };
        let device = usb::Usb::open(&adapter, takeover)?;
        println!(
            "Claimed {} on {} (045e:{}), initializing radio",
            adapter.name(),
            adapter.port,
            adapter.pid
        );
        match run_claimed(&device, &adapter, &image, stop, test_triggers, || {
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
            Err(e) => return Err(e),
        }
    }
}

fn adapter_command(args: &[String]) -> io::Result<()> {
    let usage = match args[0].as_str() {
        "rename" => {
            r#"Usage: xax rename SLOT|DEVICE_ID NAME [--port PORT]
       xax rename SLOT|DEVICE_ID --clear [--port PORT]

Example: xax rename 1 "Living Room""#
        }
        "rumble" => {
            "Usage: xax rumble on|off
       xax rumble SLOT|DEVICE_ID on|off [--port PORT]

Global off mutes all adapters without changing device preferences."
        }
        "identify" => "Usage: xax identify SLOT|DEVICE_ID [--port PORT]",
        "test-rumble" => "Usage: xax test-rumble SLOT|DEVICE_ID [--port PORT]",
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
        [cmd] if matches!(cmd.as_str(), "pair" | "paired") => {}
        [cmd, option] if cmd == "pair" && matches!(option.as_str(), "--wait" | "--stop") => {}
        [cmd, state]
            if cmd == "rumble" && port.is_none() && matches!(state.as_str(), "on" | "off") =>
        {
            if nix::unistd::Uid::effective().is_root() {
                bonds::Bonds::set_offline_rumble(state == "on")?;
                println!("Global rumble {state}.");
                return Ok(());
            }
            // All adapters owned by the driver share the same switch. Only
            // skip a port when no listener accepted the connection.
            let request = request.join(" ");
            for adapter in usb::adapters()? {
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
            if cmd == "rumble"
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
            if matches!(cmd.as_str(), "unpair" | "identify" | "test-rumble")
                && session::DeviceTarget::parse(id).is_some() => {}
        _ => return Err(invalid()),
    }
    #[cfg(feature = "experimental-wifi")]
    if let Some(port) = port.filter(|p| session::wifi::port(p)) {
        return control_socket::command(control_socket::adapter(port)?, &request.join(" "));
    }
    let adapter = if let Some(port) = port {
        find(port)?
    } else {
        let mut adapters = usb::adapters()?.into_iter();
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
            #[cfg(feature = "experimental-wifi")]
            println!("\nExperimental native Wi-Fi support · xax wifi --help");
            Ok(())
        }
        [s, id, args @ ..] if s == "control" && !args.is_empty() => control_socket::accessory(id)
            .and_then(|addr| control_socket::command(addr, &args.join(" "))),
        [s, ..]
            if matches!(
                s.as_str(),
                "pair" | "paired" | "rename" | "unpair" | "rumble" | "identify" | "test-rumble"
            ) =>
        {
            adapter_command(&args)
        }
        [s, args @ ..] if s == "status" => {
            const STATUS_USAGE: &str = "Usage: xax status [SLOT] [--port PORT] [--watch] [--json]\nSelect a slot (1–16) to see wireless history, input timing and USB errors.";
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
        #[cfg(feature = "experimental-wifi")]
        [s, args @ ..] if s == "wifi" => session::wifi::command(args),
        [s] if s == "probe" => probe(),
        [s] if s == "prepare-sleep" => power::wait_for_adapters(),
        [s, path] if s == "serve" => serve_device(path),
        [s] if s == "run" => run(None, false),
        [s, opt] if s == "run" && opt == "--takeover" => run(None, true),
        [s, port] if s == "run" && !port.is_empty() && !port.starts_with('-') => {
            run(Some(port), false)
        }
        [s, port, opt]
            if s == "run" && !port.is_empty() && !port.starts_with('-') && opt == "--takeover" =>
        {
            run(Some(port), true)
        }
        [s, port] if s == "test-triggers" => {
            stop_signals().and_then(|stop| serve(find(port)?, false, true, &stop))
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("xax: {e}");
            ExitCode::FAILURE
        }
    }
}
