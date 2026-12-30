// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Computer Wi-Fi commands and watcher selection.
use super::*;

const HELP: &str = "Optional computer Wi-Fi for Xbox Wireless
Usage: xax wifi [status]
       xax wifi on [INTERFACE]
       xax wifi off
       xax wifi mode [shared | dedicated]
       xax wifi probe INTERFACE [--share | --dedicated [--channel N]]
       xax wifi report INTERFACE
       xax wifi export-timing INTERFACE [--output FILE]
       xax wifi diagnose [INTERFACE | --port PORT [--channel N]] [--output FILE]
                         [--report-only | --capture | --observer INTERFACE]
       xax wifi calibrate INTERFACE [--output FILE]
       xax wifi replay FILE [--verbose | --compare OTHER]
       xax wifi test-radio INTERFACE [--share | --dedicated [--channel N]]
       xax wifi test-wake INTERFACE [--share | --dedicated [--channel N] [--pause-nm]]
       xax wifi run INTERFACE --auto [--share | --dedicated] [--wake]
       xax wifi run INTERFACE [--share | --dedicated [--channel N] [--pause-nm]]
                              [--pair | --saved] [--wifi-only] [--wake]

Automatic switching
  Run xax wifi for setup instructions or xax wifi status for a quick check.
  sudo xax wifi on enables the service across reboots. Dongles take priority.
  Shared mode is the default. An unblocked card works independently when
  disconnected and shares Wi-Fi when connected. With Ethernet active, Xax
  may pause scans and auto-connect on an idle card during controller use.
  Resume with sudo nmcli device set INTERFACE managed reset.
  Save a different mode with sudo xax wifi mode dedicated. The service waits
  for a disconnected card in dedicated mode. Disable with sudo xax wifi off.
  If reception stalls, Xax stops and leaves the station to the network manager.
  Check Wi-Fi before retrying with sudo xax wifi on.
  Games keep their gamepads for up to 60 seconds during Wi-Fi transitions
  and 30 seconds during receiver switches.
  Use xax pair --wait, xax paired and xax unpair SLOT without a dongle.
  Changes apply to the selected profile, including when the adapter returns.

Manual sessions
  probe        Check the card’s capabilities without changing its settings
  report       Print a shareable JSON capability report without scanning
  export-timing  Export confirmed reply timings as JSON. Use sudo for saved profiles.
  diagnose     Test a computer card or Xbox receiver and save a private log
               --capture adds a scrubbed wireless capture. See diagnose --help
               --report-only skips all radio changes and controller tests
  calibrate    Compare setup and gameplay timing on a generic card, then reconnect
  replay       Re-evaluate a diagnostic file offline without using a radio
               --compare OTHER compares Wi-Fi and direct USB on common channels
  test-radio   Briefly start the radio with pairing closed
  test-wake    Test one manual suspend and reconnect with a paired controller
               Uses the automatic profile read-only. Stop the card service first.
  run          Use the selected card until you press Ctrl-C

  --wake       Try experimental controller wake with an AP and saved controllers
               Requires the Xax systemd sleep hook. Other traffic can wake the PC.
               No Wi-Fi Direct or temporary 6 GHz roam. Off by default.

  --auto       Run the automatic service in the foreground using the saved mode
  --wifi-only  Keep using the card even when a dongle is plugged in
  --saved      Use one saved adapter profile read-only
  --pair       Open pairing once using the card’s own profile
  --dedicated  Reserve a disconnected card. With --auto or --saved and dongle
               priority, NetworkManager 1.58+ pauses scans and auto-connect.
  --channel N  Lock the card to one channel (implies --dedicated)
  --pause-nm   Require paused scans (implies --dedicated, requires NM 1.58+)
  --share      Use the card independently until Wi-Fi connects. Prefer 5 GHz
               on the same network with NetworkManager and wpa_supplicant.
               Compatible 2.4 GHz connections remain available as a fallback.
               On 6 GHz, request a temporary roam to 5 GHz and hold that AP.
               Xax pauses station power saving where supported.
               Probe only reads the cache.

  Disconnected cards scan permitted Xbox channels for pairing and reconnects.
  After repeated link problems, Xax can try a better channel once everyone
  disconnects. Compatible radios can keep live controllers on their channel
  when Wi-Fi connects on another channel. Xax uses shared channel history
  to choose between similar 5 GHz access points at startup.
  Use xax status SLOT to see channel changes or passive measurements.
  Only one radio can use a saved profile at a time. Check connected devices
  with xax status --port wifi:INTERFACE. Sharing can disrupt Wi-Fi even after
  Xax exits. Keep another connection available when sharing.";

pub(crate) fn port(value: &str) -> bool {
    value
        .strip_prefix("wifi:")
        .is_some_and(interface::valid_name)
}

fn card_mode(request: Option<Preference>, channel: Option<u8>, pause: bool) -> Option<Mode> {
    match (request, channel, pause) {
        (None | Some(Preference::Shared), None, false) => Some(Mode::Share),
        (Some(Preference::Shared), ..) => None,
        _ => Some(Mode::Dedicated(channel)),
    }
}

pub(crate) fn command(args: &[String]) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidInput, HELP);
    match args {
        [] => return toggle::overview(),
        [cmd, rest @ ..] if matches!(cmd.as_str(), "diagnose" | "calibrate") => {
            return diagnose::command(rest, cmd == "calibrate");
        }
        [cmd, file] if cmd == "replay" && !file.starts_with('-') => {
            return diagnose::replay(Path::new(file), false);
        }
        [cmd, file, flag] if cmd == "replay" && !file.starts_with('-') && flag == "--verbose" => {
            return diagnose::replay(Path::new(file), true);
        }
        [cmd, file, flag, other]
            if cmd == "replay"
                && !file.starts_with('-')
                && flag == "--compare"
                && !other.starts_with('-') =>
        {
            return diagnose::compare(Path::new(file), Path::new(other));
        }
        [cmd] if cmd == "status" => return toggle::status(),
        [cmd] if cmd == "off" => return toggle::off(),
        [cmd] if cmd == "mode" => {
            println!("{}", toggle::preference()?.name());
            return Ok(());
        }
        [cmd, mode] if cmd == "mode" => {
            return toggle::set_mode(match mode.as_str() {
                "shared" => Preference::Shared,
                "dedicated" => Preference::Dedicated,
                _ => return Err(invalid()),
            });
        }
        [cmd] if cmd == "on" => return toggle::on(None),
        [cmd, name] if cmd == "on" && interface::valid_name(name) => return toggle::on(Some(name)),
        [cmd, name] if cmd == "report" && interface::valid_name(name) => {
            return interface::report(name);
        }
        [cmd, name, rest @ ..] if cmd == "export-timing" && interface::valid_name(name) => {
            let output = match rest {
                [] => None,
                [flag, path] if flag == "--output" && !path.starts_with('-') => Some(path.as_str()),
                _ => return Err(invalid()),
            };
            return profiles::export(name, output);
        }
        [cmd, name] if cmd == "restore" && interface::valid_name(name) => {
            return nm::restore_service(name);
        }
        _ => {}
    }
    if let [flag] = args
        && matches!(flag.as_str(), "--help" | "-h")
    {
        println!("{HELP}");
        return Ok(());
    }
    let [action, name, flags @ ..] = args else {
        return Err(invalid());
    };
    if !matches!(
        action.as_str(),
        "run" | "probe" | "test-radio" | "test-wake"
    ) || !interface::valid_name(name)
    {
        return Err(invalid());
    }
    let testing = action == "test-wake";
    let mut wake = testing;
    let mut start = if testing {
        Start::TestWake
    } else {
        Start::Normal
    };
    let (mut pause, mut fixed, mut request, mut channel) = (false, false, None, None);
    let mut flags = flags.iter();
    let running = action == "run";
    while let Some(flag) = flags.next() {
        match flag.as_str() {
            "--auto" if running && start == Start::Normal => start = Start::Automatic,
            "--wake" if running && !wake => wake = true,
            "--wifi-only" if running && !fixed => fixed = true,
            "--pause-nm" if (running || testing) && !pause => pause = true,
            "--pair" if running && start == Start::Normal => start = Start::Pair,
            "--saved" if running && start == Start::Normal => start = Start::Saved,
            "--share" if request.is_none() => request = Some(Preference::Shared),
            "--dedicated" if request.is_none() => request = Some(Preference::Dedicated),
            "--channel" if channel.is_none() => {
                let ch = flags
                    .next()
                    .ok_or_else(invalid)?
                    .parse()
                    .map_err(|_| invalid())?;
                channel = Some(ch);
            }
            _ => return Err(invalid()),
        }
    }
    let automatic = start == Start::Automatic;
    if automatic && (channel.is_some() || fixed || pause) {
        return Err(invalid());
    }
    if automatic && request.is_none() {
        request = Some(toggle::preference()?);
    }
    let mode = card_mode(request, channel, pause).ok_or_else(invalid)?;
    if action == "probe" {
        return interface::probe(name, mode);
    }
    if mode == Mode::Share {
        eprintln!(
            "Sharing can interrupt Wi-Fi even after Xax exits. Keep another connection available."
        );
    }
    let stop = crate::stop_signals()?;
    let supplement =
        automatic || (!fixed && !pause && start == Start::Saved && mode != Mode::Share);
    if wake {
        eprintln!(
            "Experimental Wi-Fi wake. Unrelated traffic may wake the PC. Use the installed Xax sleep hook and keep a manual wake method available."
        );
    }
    // Even a manual dedicated run can temporarily lower an idle station.
    if running || testing || mode == Mode::Share {
        signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    }
    if testing {
        return wake::test(name, mode, pause, &stop);
    }
    if !running {
        let mode = if mode == Mode::Share {
            let station = Path::new("/sys/class/net").join(name);
            match nm::Sharing::default().next(&station, name)? {
                nm::Decision::Start(mode) => mode,
                nm::Decision::Wait(reason) => return Err(io::Error::other(reason.to_string())),
            }
        } else {
            mode
        };
        let mut plan = Plan::inspect(name, mode, false)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let shared = plan.prepare_share(name)?;
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mac = plan.mac;
        let phy = plan.phy;
        let io = socket::Socket::bind(plan.start()?, mac)?;
        io.beacon(false)?;
        for _ in 0..10 {
            std::thread::sleep(power::POLL);
            io.interfaces.channels.check_watch()?;
        }
        io.interfaces.check()?;
        drop(io);
        if let Some(mut shared) = shared {
            shared.restore()?;
        } else {
            roam::wait_for_removal(phy)?;
        }
        println!("Radio test passed. Controller connections were not tested.");
        return Ok(());
    }
    let stall = nm::marker(name, "stalled").filter(|_| automatic);
    if stall.is_some() && !toggle::selected_radio(name)? {
        eprintln!(
            "No matching Wi-Fi selection for {name}. Check the card, then run xax wifi off and xax wifi on {name}."
        );
        return Ok(());
    }
    interface::computer(name, mode)?;
    crate::check_inputs()?;
    let port = format!("wifi:{name}");
    let station = Path::new("/sys/class/net").join(name);
    use status::{Retry, WifiState};
    let watcher = automatic
        .then(|| watcher::Watcher::bind(&port))
        .transpose()?;
    let publish = |state| {
        if let Some(service) = &watcher {
            service.publish(state);
        }
    };
    use nm::Decision;
    let mut waiting = false;
    let mut sharing = nm::Sharing::default();
    // A failed trial must re-enter the regular planner exactly once.
    // Never re-arm on a controller loss, station change or dongle handoff.
    let mut split = automatic && !wake && mode == Mode::Share;
    let preference = roam::Preference::default();
    let mut card = || {
        if Path::new(power::SLEEP).is_dir() {
            publish(WifiState::Suspended);
            return Ok(());
        }
        if watcher
            .as_ref()
            .is_some_and(|service| service.pause(&stop, || false))
        {
            return Ok(());
        }
        let (session_mode, pause) = if mode == Mode::Share {
            let selected = match sharing.next(&station, name) {
                Err(e) if automatic => {
                    if !waiting {
                        eprintln!("Cannot check Wi-Fi on {name}: {e}");
                    }
                    publish(WifiState::Failed {
                        reason: e.to_string(),
                        retry: Retry::NextCheck,
                    });
                    waiting = true;
                    return Ok(());
                }
                result => result?,
            };
            (selected, false)
        } else if supplement {
            let link = interface::link(&station)?;
            match nm::dedicated(name, link)? {
                nm::Action::Wait => (
                    Decision::Wait(match link {
                        interface::Link::Blocked => WifiState::Blocked,
                        interface::Link::Connected => WifiState::WaitingForDisconnect,
                        interface::Link::Disconnected => WifiState::WaitingForNetwork,
                    }),
                    false,
                ),
                nm::Action::Pause => (Decision::Start(mode), true),
                nm::Action::Leave => (Decision::Start(mode), false),
            }
        } else {
            if pause {
                nm::require_reset()?;
            }
            (Decision::Start(mode), pause)
        };
        let session_mode = match session_mode {
            Decision::Start(mode) => mode,
            Decision::Wait(reason) => {
                if !waiting {
                    println!("{name} · {reason}.");
                    waiting = true;
                }
                publish(reason);
                return Ok(());
            }
        };
        waiting = false;
        publish(WifiState::Starting);
        let role = if fixed { Role::Fixed } else { Role::Supplement };
        let plan = if wake {
            Plan::with_wake(name, session_mode, automatic)
        } else {
            Plan::inspect(name, session_mode, false)
        };
        // Only a read-only planning failure may resume on a change
        // without carrier loss. Never retry a run or cleanup error here.
        let admission = plan
            .as_ref()
            .err()
            .and_then(interface::Admission::from_error);
        match plan.and_then(|mut plan| {
            plan.preference = preference.clone();
            if session_mode == Mode::Share {
                plan.allow_audio_split = std::mem::take(&mut split);
            }
            run(
                plan,
                name,
                (&port, watcher.as_ref()),
                start,
                pause,
                &stop,
                role,
            )
        }) {
            // Handle a confirmed stall before a concurrent carrier change
            // can hide it. Exit without a systemd restart or a second roam.
            Err(e) if reception_stalled(&e) => {
                if let Some(marker) = &stall
                    && let Err(error) = std::fs::write(marker, [])
                {
                    eprintln!("Could not mark Wi-Fi reception stall: {error}");
                }
                return Err(e);
            }
            Err(e) if mode == Mode::Share && is_station_change(&e) => {
                publish(WifiState::Recovering);
                println!("{e}.");
            }
            // A dongle can arrive after the last scan and reserve this
            // profile during card setup. Yield without killing the watcher.
            Err(e)
                if !fixed
                    && e.kind() == io::ErrorKind::AddrInUse
                    && crate::watch::dongle_present(&usb::adapters()?) =>
            {
                return Ok(());
            }
            Err(e) if mode == Mode::Share => {
                let attempted = if session_mode == Mode::Independent {
                    interface::Link::Disconnected
                } else {
                    interface::Link::Connected
                };
                if !interface::link(&station).is_ok_and(|now| now != attempted) {
                    if !automatic {
                        return Err(e);
                    }
                    let state = sharing.failed(&station, attempted, admission, &e);
                    eprintln!("Cannot use {name}: {state}");
                    publish(state);
                    waiting = true;
                    return Ok(());
                }
            }
            // A station can start connecting during dedicated setup.
            Err(e) if supplement => {
                let link = interface::link(&station)?;
                let expected = if pause {
                    nm::Action::Pause
                } else {
                    nm::Action::Leave
                };
                if link != interface::Link::Disconnected
                    || (e.kind() == io::ErrorKind::ResourceBusy
                        && nm::dedicated(name, link)? != expected)
                {
                    return Ok(());
                }
                return Err(e);
            }
            Ok(_) => {}
            Err(e) => return Err(e),
        }
        // A later handoff must not reopen a pairing invitation.
        if start == Start::Pair {
            start = Start::Normal;
        }
        Ok::<_, io::Error>(())
    };
    // Systemd already starts one service per dongle, including models
    // explicitly configured for direct USB. Without the installation the
    // foreground watcher serves the dongle itself using the stock driver.
    let standby = || publish(WifiState::Standby);
    let target = if fixed {
        crate::watch::Target::Card(&mut card)
    } else {
        let managed = Path::new("/run/systemd/system").is_dir()
            && [
                "/usr/local/lib/systemd/system/xax@.service",
                "/etc/systemd/system/xax@.service",
            ]
            .iter()
            .any(|p| Path::new(p).is_file());
        crate::watch::Target::Supplement {
            name,
            managed,
            card: &mut card,
            standby: &standby,
        }
    };
    crate::watch::run(target, &stop, |adapter| {
        crate::serve(
            adapter,
            &crate::Backend::Wifi { native_wake: true },
            false,
            &stop,
        )
    })
}

#[test]
fn sharing_is_the_default_and_dedicated_options_stay_explicit() {
    assert_eq!(card_mode(None, None, false), Some(Mode::Share));
    assert_eq!(
        card_mode(Some(Preference::Shared), None, false),
        Some(Mode::Share)
    );
    assert_eq!(
        card_mode(Some(Preference::Dedicated), None, false),
        Some(Mode::Dedicated(None))
    );
    assert_eq!(card_mode(None, None, true), Some(Mode::Dedicated(None)));
    assert_eq!(
        card_mode(None, Some(36), false),
        Some(Mode::Dedicated(Some(36)))
    );
    assert_eq!(card_mode(Some(Preference::Shared), Some(36), false), None);
    assert_eq!(card_mode(Some(Preference::Shared), None, true), None);
}
