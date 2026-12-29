// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Follow a running Xax session from a separate computer radio.
//! The target may be using direct USB and have no Linux netdev at all.
use super::*;
use std::{
    sync::{Arc, mpsc},
    thread,
};

fn current(port: &str) -> io::Result<(Mac, u8)> {
    let reply = control_socket::request(control_socket::adapter(port)?, "diagnostic-radio")
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                "start the selected radio with this version of Xax before using --observer",
            )
        })?;
    let (mac, channel): (Mac, u8) =
        serde_json::from_str(&reply).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    if mac[0] != 0x62 || !interface::CHANNELS.contains(&channel) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((mac, channel))
}

// Consent is tied to one station generation and, for takeover, one
// NetworkManager activation. Nothing in this object is serialized.
pub(super) struct Candidate {
    name: String,
    link: (u32, u64),
    phy: u32,
    rejoin: Option<Rejoin>,
}

impl Candidate {
    fn inspect(name: &str, target_phy: Option<u32>, channel: Option<u8>) -> io::Result<Self> {
        let station = Path::new("/sys/class/net").join(name);
        let plan = interface::Observer::inspect(name, channel)?;
        let phy = plan.phy;
        if Some(phy) == target_phy {
            return Err(io::Error::other("the observer must use a different radio"));
        }
        let link = interface::connection(&station)?;
        if link.0 != plan.parent {
            return Err(station_changed());
        }
        exclusive(&station, phy, None)?;
        let rejoin = match interface::link(&station)? {
            interface::Link::Blocked => return Err(io::ErrorKind::NetworkDown.into()),
            interface::Link::Connected => Some(Rejoin::inspect(name, plan.parent, phy)?),
            interface::Link::Disconnected => {
                match nm::dedicated(name, interface::Link::Disconnected)? {
                    nm::Action::Pause => (),
                    nm::Action::Leave if nm::device_state(name)? == 10 => (),
                    _ => return Err(io::ErrorKind::ResourceBusy.into()),
                }
                None
            }
        };
        Ok(Self {
            name: name.into(),
            link,
            phy,
            rejoin,
        })
    }
}

pub(super) enum Choice {
    Observer(Candidate),
    Local,
    Cancel,
}

fn continue_without(
    direct: bool,
    ask: impl FnOnce(&str) -> io::Result<String>,
) -> io::Result<bool> {
    let question = if direct {
        "No independent capture. Continue with session diagnostics only, including USB counters when available? [y/N]"
    } else {
        "No independent capture. Continue with the local monitor only? [y/N]"
    };
    println!("  Warning! Local evidence cannot confirm what went over the air.");
    Ok(matches!(ask(question)?.as_str(), "y" | "yes"))
}

pub(super) fn fallback(log: &mut Log, direct: bool, stop: &AtomicBool) -> io::Result<bool> {
    let yes = !stop.load(Ordering::Relaxed) && continue_without(direct, |p| answer(p, Some(stop)))?;
    log.check(
        Step::Observer,
        Grade::Skipped,
        if yes {
            Reason::Unavailable
        } else {
            Reason::Declined
        },
    )?;
    Ok(yes)
}

pub(super) fn select(
    log: &mut Log,
    station: Option<&str>,
    channel: Option<u8>,
    direct: bool,
    stop: &AtomicBool,
) -> io::Result<Choice> {
    let target_phy = station
        .map(|name| {
            std::fs::read_to_string(
                Path::new("/sys/class/net")
                    .join(name)
                    .join("phy80211/index"),
            )?
            .trim()
            .parse::<u32>()
            .map_err(io::Error::other)
        })
        .transpose();
    let mut cards = Vec::new();
    match target_phy.and_then(|phy| Ok((phy, toggle::cards()?))) {
        Ok((phy, names)) => {
            for name in names {
                if Some(name.as_str()) != station
                    && let Ok(c) = Candidate::inspect(&name, phy, channel)
                {
                    cards.push(c);
                }
            }
        }
        Err(e) => log.error(Step::Observer, &e)?,
    }
    cards.sort_by_key(|c| c.rejoin.is_some());
    if cards.is_empty() {
        println!("  No compatible independent Wi-Fi card detected.");
    } else {
        ui::section("Optional independent capture");
        for (i, c) in cards.iter().enumerate() {
            println!(
                "  {}  {}  ({})",
                i + 1,
                c.name,
                if c.rejoin.is_some() {
                    "connected, disconnects Wi-Fi"
                } else {
                    "idle"
                }
            );
        }
        let mut choice = None;
        if cards.len() == 1 {
            choice = cards.pop();
        } else {
            let input = answer(
                "Choose a card by number, or press Enter to skip.",
                Some(stop),
            )?;
            if let Some(idx) = input
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .filter(|i| *i < cards.len())
            {
                choice = Some(cards.swap_remove(idx));
            }
        }
        if let Some(c) = choice
            && consent(&c.name, c.rejoin.is_some(), |p| answer(p, Some(stop)))?
            && !stop.load(Ordering::Relaxed)
        {
            log.check(Step::Observer, Grade::Pass, Reason::Complete)?;
            return Ok(Choice::Observer(c));
        }
    }
    Ok(if fallback(log, direct, stop)? {
        Choice::Local
    } else {
        Choice::Cancel
    })
}

pub(super) fn choose(log: &mut Log, port: &str, stop: &Arc<AtomicBool>) -> io::Result<()> {
    let (_, channel) = log.checked(Step::Service, current(port))?;
    let choice = select(log, None, Some(channel), true, stop)?;
    follow(log, port, choice, stop)
}

// Another managed interface, hotspot or monitor can share this phy. Even
// an interface with no carrier can be in the process of connecting.
fn exclusive(station: &Path, phy: u32, monitor: Option<u32>) -> io::Result<()> {
    for entry in std::fs::read_dir(station.join("phy80211/device/net"))? {
        let other = entry?.path();
        if other.file_name() == station.file_name() || !other.join("phy80211").try_exists()? {
            continue;
        }
        let other_phy = std::fs::read_to_string(other.join("phy80211/index"))?;
        if other_phy.trim().parse::<u32>().map_err(io::Error::other)? == phy
            && Some(interface::index(&other)?) != monitor
            && interface::interface_up(&other)?
        {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                "another interface is using this observer radio. Choose a separate Wi-Fi card",
            ));
        }
    }
    Ok(())
}

fn check_station(
    station: &Path,
    link: (u32, u64),
    phy: u32,
    monitor: Option<u32>,
) -> io::Result<()> {
    if !nm::same_station(station, link.0, Some(phy))?
        || interface::connection(station)? != link
        || interface::link(station)? != interface::Link::Disconnected
        || interface::interface_up(station)?
    {
        return Err(station_changed());
    }
    exclusive(station, phy, monitor)
}

fn consent(
    name: &str,
    connected: bool,
    ask: impl FnOnce(&str) -> io::Result<String>,
) -> io::Result<bool> {
    println!(
        "  Use {name} as a separate monitor for up to 60 seconds if connected or 10 minutes if idle. Automatic connections may pause.\n  Xax saves only Xbox frame headers with addresses replaced. Ctrl-C stops capture and starts cleanup."
    );
    if connected {
        println!(
            "  WARNING: {name} is connected. Taking it over will disconnect Wi-Fi.\n  Internet access, VPNs and SSH sessions may drop. Use a local terminal or another connection.\n  Xax will try to reconnect the same profile. You may need to reconnect manually."
        );
        Ok(ask("Type takeover to disconnect this card, or press Enter to cancel.")? == "takeover")
    } else {
        println!(
            "  {name} is disconnected. Xax may temporarily bring the idle station down and will try to restore it."
        );
        Ok(matches!(
            ask("Start capture on this card? [y/N]")?.as_str(),
            "y" | "yes"
        ))
    }
}

// Keep the activation and profile in memory only. A changed activation
// invalidates consent even if the new connection uses the same profile.
struct Rejoin {
    name: String,
    station: PathBuf,
    parent: u32,
    phy: u32,
    activation: String,
    uuid: String,
    pending: bool,
}

fn profile(activation: &str) -> io::Result<String> {
    let id = nm::nmcli(&[
        "-g",
        "connection.uuid",
        "connection",
        "show",
        "apath",
        activation,
    ])?;
    if id.len() != 36
        || !id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
    {
        return Err(io::Error::other(
            "no saved NetworkManager profile to restore",
        ));
    }
    Ok(id)
}

impl Rejoin {
    fn inspect(name: &str, parent: u32, phy: u32) -> io::Result<Self> {
        if nm::device_state(name)? != 100 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "takeover needs an active NetworkManager connection. Choose a disconnected card instead",
            ));
        }
        nm::require_reset().map_err(|_| io::Error::new(io::ErrorKind::Unsupported,
            "taking over a connected card needs NetworkManager and nmcli 1.58+ to restore management"))?;
        let activation = roam::activation(name)?.ok_or_else(station_changed)?;
        let uuid = profile(&activation)?;
        Ok(Self {
            name: name.to_owned(),
            station: Path::new("/sys/class/net").join(name),
            parent,
            phy,
            activation,
            uuid,
            pending: false,
        })
    }

    fn disconnect(&mut self) -> io::Result<()> {
        if nm::device_state(&self.name)? != 100
            || roam::activation(&self.name)?.as_deref() != Some(self.activation.as_str())
            || profile(&self.activation)? != self.uuid
            || !nm::same_station(&self.station, self.parent, Some(self.phy))?
            || interface::link(&self.station)? != interface::Link::Connected
        {
            return Err(station_changed());
        }
        // A command can time out after the manager has already acted.
        self.pending = true;
        nm::nmcli_wait("10", &["device", "disconnect", &self.name])?;
        Ok(())
    }

    fn restore(&mut self) -> io::Result<()> {
        if !std::mem::take(&mut self.pending) {
            return Ok(());
        }
        let name = self.name.as_str();
        let same = || {
            if !nm::same_station(&self.station, self.parent, Some(self.phy))? {
                return Err(station_changed());
            }
            Ok(())
        };
        // After managed reset the device can briefly be unavailable.
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            same()?;
            let state = nm::device_state(name)?;
            if let Some(active) = roam::activation(name)? {
                if profile(&active)? != self.uuid {
                    return Err(io::Error::other(
                        "another profile is now active. Leaving it connected",
                    ));
                }
                if state == 100 && interface::link(&self.station)? == interface::Link::Connected {
                    return same();
                }
            } else if state == 30
                && interface::link(&self.station)? == interface::Link::Disconnected
            {
                same()?;
                nm::nmcli_wait(
                    "30",
                    &["connection", "up", "uuid", &self.uuid, "ifname", name],
                )
                .map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        "NetworkManager could not reconnect the original Wi-Fi profile",
                    )
                })?;
                same()?;
                if nm::device_state(name)? == 100
                    && interface::link(&self.station)? == interface::Link::Connected
                    && profile(&roam::activation(name)?.ok_or_else(station_changed)?)? == self.uuid
                {
                    return Ok(());
                }
                return Err(station_changed());
            }
            if Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "could not verify Wi-Fi restoration",
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl Drop for Rejoin {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            let _ = writeln!(
                io::stderr(),
                "Check Wi-Fi on {} and reconnect manually if needed ({e}).",
                self.name
            );
        }
    }
}

type Tune = (u8, mpsc::Sender<u32>);

// This owner also runs the time limit while a user prompt or the main
// controller trial is blocked. Closing the sender requests immediate cleanup.
pub(super) struct Partner {
    // Announce a planned handback before removing the monitor. The packet
    // reader can still be polling when the timeout expires mid-trial.
    pub expired: Arc<AtomicBool>,
    requests: Option<mpsc::Sender<Tune>>,
    owner: Option<thread::JoinHandle<Outcome>>,
}

#[derive(Default)]
pub(super) struct Outcome {
    pub failure: Option<io::Error>,
    pub cleanup: Option<io::Error>,
}

impl Partner {
    pub fn start(candidate: Candidate, stop: &Arc<AtomicBool>) -> io::Result<Self> {
        let stop = Arc::clone(stop);
        let expired = Arc::new(AtomicBool::new(false));
        let limit = Arc::clone(&expired);
        let (tx, rx) = mpsc::channel::<Tune>();
        let owner = thread::Builder::new().spawn(move || {
            let Ok(first) = rx.recv() else {
                return Outcome::default();
            };
            own(candidate, first, rx, &stop, &limit).unwrap_or_else(|e| Outcome {
                failure: Some(e),
                cleanup: None,
            })
        })?;
        Ok(Self {
            expired,
            requests: Some(tx),
            owner: Some(owner),
        })
    }

    pub fn tune(&self, channel: u8) -> Option<u32> {
        let (tx, rx) = mpsc::channel();
        self.requests.as_ref()?.send((channel, tx)).ok()?;
        rx.recv().ok()
    }

    pub fn finished(&self) -> bool {
        self.expired.load(Ordering::Acquire)
            || self
                .owner
                .as_ref()
                .is_none_or(thread::JoinHandle::is_finished)
    }

    pub fn finish(&mut self) -> io::Result<Outcome> {
        drop(self.requests.take());
        self.owner.take().map_or(Ok(Outcome::default()), |owner| {
            owner.join().map_err(|_| {
                io::Error::other("observer stopped unexpectedly. Check your Wi-Fi connection")
            })
        })
    }
}

impl Drop for Partner {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn own(
    candidate: Candidate,
    (mut channel, ready): Tune,
    requests: mpsc::Receiver<Tune>,
    stop: &AtomicBool,
    expired: &AtomicBool,
) -> io::Result<Outcome> {
    let Candidate {
        name,
        phy,
        link,
        mut rejoin,
    } = candidate;
    let name = name.as_str();
    let station = Path::new("/sys/class/net").join(name);
    let _reservation =
        status::Server::reserve(&format!("wifi:{name}")).map_err(|e| match e.kind() {
            io::ErrorKind::AddrInUse => io::Error::new(
                io::ErrorKind::ResourceBusy,
                "Xax is already using the observer",
            ),
            _ => e,
        })?;
    let _active = power::try_active_lock(&Bonds::state_dir()?, Path::new(power::SLEEP))?
        .ok_or(io::ErrorKind::Interrupted)?;
    let plan = interface::Observer::inspect(name, Some(channel))?;
    if phy != plan.phy
        || link.0 != plan.parent
        || interface::connection(&station)? != link
        || !nm::same_station(&station, plan.parent, Some(phy))?
    {
        return Err(station_changed());
    }
    exclusive(&station, phy, None)?;
    let until = Instant::now() + Duration::from_secs(if rejoin.is_some() { 60 } else { 600 });
    let mut paused = None;
    let mut lowered = None;
    let result = (|| {
        if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if let Some(wifi) = &mut rejoin {
            writeln!(io::stdout(), "  Disconnecting {name} for capture.")?;
            if stop.load(Ordering::Relaxed) || Instant::now() >= until {
                return Err(io::ErrorKind::Interrupted.into());
            }
            wifi.disconnect()?;
        }
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let idle = interface::connection(&station)?;
        if idle.0 != plan.parent || (rejoin.is_none() && idle != link) {
            return Err(station_changed());
        }
        match nm::dedicated(name, interface::link(&station)?)? {
            nm::Action::Pause => paused = Some(nm::Pause::for_observer(name, plan.parent, phy)?),
            nm::Action::Leave if nm::device_state(name)? == 10 => (),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::ResourceBusy,
                    "the observer is busy or NetworkManager cannot safely pause automatic connections",
                ));
            }
        }
        exclusive(&station, phy, None)?;
        lowered = nm::Lowered::start(name, plan.parent, phy)?;
        check_station(&station, idle, phy, None)?;
        if stop.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let monitor = plan.passive_monitor(channel)?;
        if ready.send(monitor).is_err() {
            return Ok(());
        }
        loop {
            let request = requests.recv_timeout(Duration::from_millis(200));
            // On cancellation the caller stops and joins both readers
            // before closing the request channel. Keep the hard limit
            // independent of prompts or a stalled controller loop.
            if matches!(request, Err(mpsc::RecvTimeoutError::Disconnected)) {
                return Ok(());
            }
            if Instant::now() >= until {
                expired.store(true, Ordering::Release);
                return Ok(());
            }
            if Path::new(power::SLEEP).try_exists()? {
                return Err(io::ErrorKind::Interrupted.into());
            }
            check_station(&station, idle, phy, Some(monitor))?;
            if let Ok((next, reply)) = request {
                if next != channel {
                    plan.tune_observer(monitor, next)?;
                    channel = next;
                }
                if reply.send(monitor).is_err() {
                    return Ok(());
                }
            }
        }
    })();
    drop(plan);
    let removed = roam::wait_for_removal(phy);
    let restored = lowered.as_mut().map_or(Ok(()), nm::Lowered::restore);
    let resumed = paused.as_mut().map_or(Ok(()), nm::Pause::restore);
    let disconnected = rejoin.as_ref().is_some_and(|connection| connection.pending);
    let reconnected = rejoin.as_mut().map_or(Ok(()), Rejoin::restore);
    let cleanup = removed.and(restored).and(resumed).and(reconnected);
    // Even a blocked or closed terminal must not delay station restoration.
    if expired.load(Ordering::Acquire) {
        let _ = writeln!(io::stdout(), "  Observer time limit reached.");
    }
    if cleanup.is_err() {
        let _ = writeln!(
            io::stderr(),
            "  Check Wi-Fi on {name}. Reconnect manually if needed."
        );
    } else if disconnected {
        let _ = writeln!(io::stdout(), "  Wi-Fi restored on {name}.");
    } else {
        let _ = writeln!(io::stdout(), "  Observer released on {name}.");
    }
    Ok(Outcome {
        failure: result.err(),
        cleanup: cleanup.err(),
    })
}

pub(super) fn run(log: &mut Log, port: &str, name: &str, stop: &Arc<AtomicBool>) -> io::Result<()> {
    let station = port.strip_prefix("wifi:");
    if station == Some(name) {
        return log.checked(
            Step::Station,
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the observer must be a different radio from the Xax target",
            )),
        );
    }
    let (_, ch) = log.checked(Step::Service, current(port))?;
    let candidate = (|| {
        let target = station
            .map(|s| {
                std::fs::read_to_string(Path::new("/sys/class/net").join(s).join("phy80211/index"))?
                    .trim()
                    .parse::<u32>()
                    .map_err(io::Error::other)
            })
            .transpose()?;
        Candidate::inspect(name, target, Some(ch))
    })();
    let choice = match candidate {
        Ok(c) if consent(&c.name, c.rejoin.is_some(), |p| answer(p, Some(stop)))? => {
            Choice::Observer(c)
        }
        Ok(_) => Choice::Cancel,
        Err(e) => {
            log.error(Step::Observer, &e)?;
            if fallback(log, true, stop)? {
                Choice::Local
            } else {
                Choice::Cancel
            }
        }
    };
    follow(log, port, choice, stop)
}

fn follow(log: &mut Log, port: &str, choice: Choice, stop: &Arc<AtomicBool>) -> io::Result<()> {
    if matches!(choice, Choice::Cancel) || stop.load(Ordering::Relaxed) {
        return log.check(Step::Consent, Grade::Skipped, Reason::Declined);
    }
    let (mac, mut channel) = log.checked(Step::Service, current(port))?;
    log.watch(port)?;
    let initial = log.checked(Step::Service, live::poll(port, mac))?;
    let direct = initial.usb.is_some();
    if direct && initial.scan_remaining_ms == Some(0) {
        println!(
            "  No saved-controller scan is running. The receiver is listening on channel {}. To record the scan, start diagnostics just after starting Direct USB.",
            initial.channel
        );
    }
    log.sample(initial)?;
    if let Choice::Observer(c) = choice {
        log.enable_capture()?;
        log.partner = Some(Partner::start(c, stop)?);
    }
    let result = (|| {
        let until = Instant::now() + Duration::from_secs(60);
        let mut first = true;
        loop {
            if stop.load(Ordering::Relaxed) || Instant::now() >= until {
                break;
            }
            if !log.prepare_observer(channel, true, stop)? {
                break;
            }
            let mut started = false;
            let mut run = |log: &mut Log, worker: Option<&air::Worker>| {
                started = true;
                if first {
                    println!(
                        "  Reproduce the issue now. Recording session milestones for up to 60 seconds. Ctrl-C finishes early."
                    );
                    first = false;
                }
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    if stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()? {
                        return Ok(None);
                    }
                    if worker.is_some_and(air::Worker::finished)
                        || log.partner.as_ref().is_some_and(Partner::finished)
                    {
                        return Ok(None);
                    }
                    let sample = live::poll(port, mac)?;
                    if sample.usb.is_some() != direct {
                        return Err(station_changed());
                    }
                    let next = sample.channel;
                    log.sample(sample)?;
                    if next != channel {
                        println!("  Target changed channel from {channel} to {next}.");
                        return Ok(Some(next));
                    }
                }
                Ok(None)
            };
            let next = if let Some(monitor) = log.independent {
                match log.monitor(monitor, mac, channel, true, stop, &mut run) {
                    Err(_) if !started => {
                        log.release_observer()?;
                        if fallback(log, true, stop)? {
                            continue;
                        }
                        break;
                    }
                    outcome => outcome?,
                }
            } else {
                run(log, None)?
            };
            let Some(next) = next else { break };
            channel = next;
        }
        Ok(())
    })();
    let cleanup = log.release_observer();
    log.checked(Step::Capture, result)?;
    cleanup
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn local_only_requires_explicit_yes() -> io::Result<()> {
        for direct in [true, false] {
            for (reply, expected) in [
                ("y", true),
                ("yes", true),
                ("", false),
                ("n", false),
                ("takeover", false),
                ("1", false),
            ] {
                assert_eq!(
                    continue_without(direct, |_| Ok(reply.to_owned()))?,
                    expected
                );
            }
        }
        Ok(())
    }

    #[test]
    fn observer_takeover_requires_specific_consent() -> io::Result<()> {
        for response in ["", "n", "y", "yes", "takeover"] {
            let ask = |_: &str| Ok(response.to_owned());
            assert_eq!(consent("card", true, ask)?, response == "takeover");
            assert_eq!(
                consent("card", false, ask)?,
                matches!(response, "y" | "yes")
            );
        }
        Ok(())
    }

    #[test]
    fn observer_stops_on_a_carrier_change_replacement_or_busy_sibling() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-observer-XXXXXX")?;
        let station = dir.join("card");
        let sibling = station.join("phy80211/device/net/other");
        fs::create_dir_all(sibling.join("phy80211"))?;
        for (name, value) in [
            ("ifindex", "9"),
            ("carrier", "0"),
            ("carrier_changes", "2"),
            ("flags", "0"),
            ("phy80211/index", "3"),
        ] {
            fs::write(station.join(name), value)?;
        }
        fs::write(sibling.join("phy80211/index"), "3")?;
        fs::write(sibling.join("ifindex"), "12")?;
        fs::write(sibling.join("flags"), "0x1")?;
        let check = |monitor| check_station(&station, (9, 2), 3, monitor);
        assert_eq!(check(None).unwrap_err().kind(), io::ErrorKind::ResourceBusy);
        check(Some(12))?;
        fs::write(sibling.join("flags"), "0")?;
        check(None)?;
        for (name, value, initial) in [
            ("ifindex", "10", "9"),
            ("phy80211/index", "4", "3"),
            ("carrier_changes", "4", "2"),
            ("carrier", "1", "0"),
            ("flags", "1", "0"),
        ] {
            fs::write(station.join(name), value)?;
            assert!(is_station_change(&check(None).unwrap_err()));
            fs::write(station.join(name), initial)?;
        }
        fs::remove_dir_all(dir)
    }

    #[test]
    #[ignore = "needs the private NetworkManager and sysfs in tests/wifi-toggle.sh"]
    fn observer_handoff() -> io::Result<()> {
        assert_eq!(std::env::var("XAX_TEST_OBSERVER").as_deref(), Ok("yes"));
        let observer = status::Server::reserve("wifi:wl-card")?;
        assert!(status::Server::bind("wifi:wl-card").is_err());
        assert!(status::read("wifi:wl-card").is_err());
        drop(observer);
        let _session = status::Server::bind("wifi:wl-card")?;
        assert!(status::Server::reserve("wifi:wl-card").is_err());

        const ORIGINAL: &str = "/org/freedesktop/NetworkManager/ActiveConnection/8";
        const OTHER: &str = "/org/freedesktop/NetworkManager/ActiveConnection/9";
        let inspect = || Rejoin::inspect("wl-card", 23, 5);
        let actions = || fs::read_to_string("/tmp/observer-actions");
        let mut wifi = inspect()?;
        fs::write("/tmp/activation", OTHER)?;
        assert!(wifi.disconnect().is_err());
        assert!(!Path::new("/tmp/observer-actions").exists());
        fs::write("/tmp/activation", ORIGINAL)?;
        wifi.disconnect()?;
        let mut pause = nm::Pause::for_observer("wl-card", 23, 5)?;
        pause.restore()?;
        wifi.restore()?;
        wifi.restore()?;
        assert_eq!(actions()?, "disconnect\npause\nreset\nrejoin\n");

        // Cleanup must run even if the disconnect reply itself was lost.
        fs::write("/tmp/disconnect-timeout", "")?;
        assert!(inspect()?.disconnect().is_err());
        fs::remove_file("/tmp/disconnect-timeout")?;
        assert!(actions()?.ends_with("disconnect\nrejoin\n"));

        let mut wifi = inspect()?;
        wifi.disconnect()?;
        fs::write("/tmp/activation", OTHER)?;
        fs::write("/tmp/nm-state", "100")?;
        fs::write("/sys/class/net/wl-card/carrier", "1")?;
        assert!(wifi.restore().is_err());
        assert!(actions()?.ends_with("disconnect\n"));
        Ok(())
    }
}
