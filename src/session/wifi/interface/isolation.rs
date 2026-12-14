//! Opt-in hardware test. Exercise concurrent roles without a packet socket,
//! controller identity, pairing window, or changes to saved connections.
use super::*;
use crate::session::wifi::{automatic_port, nm::nmcli};
use std::{net::Ipv4Addr, process::Stdio};

fn gateway(name: &str) -> io::Result<Ipv4Addr> {
    nmcli(&["-g", "IP4.GATEWAY", "device", "show", name])?
        .parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_private)
        .ok_or_else(|| {
            io::Error::other("need a private IPv4 gateway on the selected Wi-Fi station")
        })
}

fn ping(name: &str, ip: Ipv4Addr) -> io::Result<bool> {
    Ok(Command::new("/usr/bin/ping")
        .args([
            "-4",
            "-n",
            "-I",
            name,
            "-c",
            "1",
            "-W",
            "1",
            &ip.to_string(),
        ])
        .stdout(Stdio::null())
        .status()?
        .success())
}

fn received(name: &str) -> io::Result<u64> {
    fs::read_to_string(format!("/sys/class/net/{name}/statistics/rx_packets"))?
        .trim()
        .parse()
        .map_err(|_| invalid())
}

// Some mt76 drivers expose their software receive queues. If already
// accessible, report numeric queue, queued, head and tail only.
fn queues(phy: u32) -> String {
    let file = format!("/sys/kernel/debug/ieee80211/phy{phy}/mt76/rx-queues");
    let Ok(rows) = fs::read_to_string(file) else {
        return String::new();
    };
    queue_summary(&rows)
}

fn queue_summary(rows: &str) -> String {
    let mut summary = String::new();
    for row in rows.lines().take(10) {
        let mut fields = row.split('|').map(|v| v.trim().parse::<u32>());
        if let [Some(Ok(q)), Some(Ok(n)), Some(Ok(head)), Some(Ok(tail))] =
            std::array::from_fn(|_| fields.next())
        {
            summary.push_str(&format!(" q{q}={n}/{head}/{tail}"));
        }
    }
    summary
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Station,
    Ap,
    Monitor,
    Both,
}

struct Trial<'a> {
    name: &'a str,
    ip: Ipv4Addr,
    link: (u32, u64),
    phy: u32,
    channel: u8,
    stop: &'a AtomicBool,
}

impl Trial<'_> {
    fn check(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) || Path::new(crate::power::SLEEP).is_dir() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if connection(&Path::new("/sys/class/net").join(self.name))? != self.link {
            return Err(io::Error::other("station changed during test"));
        }
        Ok(())
    }

    fn phase(&self, phase: Phase, duration: Duration) -> io::Result<()> {
        self.check()?;
        let plan = Plan::inspect(self.name, Mode::Share, true)?;
        if plan.parent != self.link.0
            || plan.phy != self.phy
            || plan.roam.is_some()
            || plan.scan[0] != self.channel
            || gateway(self.name)? != self.ip
        {
            return Err(io::Error::other("shared connection changed"));
        }
        let monitor = format!("xax{}rx", plan.phy);
        let ap = matches!(phase, Phase::Ap | Phase::Both)
            .then(|| plan.create(AP, &format!("xax{}ap", plan.phy), Some(&plan.mac)))
            .transpose()?;
        let observe = matches!(phase, Phase::Monitor | Phase::Both);
        if observe {
            plan.create(MONITOR, &monitor, None)?;
        }
        let channels = ap.map(|ap| Channels {
            parent: plan.parent,
            shared_monitor: observe.then(|| monitor.clone()),
            ap,
            mac: plan.mac,
            channel: Arc::new(Mutex::new(self.channel)),
        });
        let station = || {
            check_station(
                &query(&plan.nl, plan.parent)?,
                Some(frequency(self.channel)),
            )
        };
        self.check()?;
        station()?;
        if let Some(channels) = &channels {
            channels.start_ap(&plan.nl, self.channel, false)?;
        }
        let start = Instant::now();
        let mut next = Duration::ZERO;
        let mut misses = 0;
        let mut rx = received(self.name)?;
        let monitor_rx = || if observe { received(&monitor) } else { Ok(0) };
        let mut mon = monitor_rx()?;
        loop {
            self.check()?;
            station()?;
            if let Some(ap) = ap {
                let info = query(&plan.nl, ap)?;
                if number(&info, FREQ) != Some(frequency(self.channel))
                    || number(&info, IFTYPE) != Some(AP)
                {
                    return Err(io::Error::other("test access point changed"));
                }
            }
            if start.elapsed() >= next {
                if ping(self.name, self.ip)? {
                    misses = 0;
                } else {
                    misses += 1;
                }
                let now = received(self.name)?;
                let seen = monitor_rx()?;
                println!(
                    "{phase:?} +{}s · Wi-Fi RX +{}, monitor RX +{}, missed probes {misses}{}",
                    start.elapsed().as_secs(),
                    now.saturating_sub(rx),
                    seen.saturating_sub(mon),
                    queues(plan.phy)
                );
                rx = now;
                mon = seen;
                if misses >= 3 {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{phase:?} stopped after three unanswered Wi-Fi gateway probes"),
                    ));
                }
                if start.elapsed() >= duration && misses == 0 {
                    return Ok(());
                }
                next = if misses == 0 {
                    (next + Duration::from_secs(10)).min(duration)
                } else {
                    start.elapsed()
                };
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

#[test]
#[ignore = "temporarily shares the selected Wi-Fi card, use tests/wifi-isolate.sh"]
fn shared_radio_roles() -> io::Result<()> {
    let name = std::env::var("XAX_ISOLATE_WIFI")
        .map_err(|_| io::Error::other("use tests/wifi-isolate.sh"))?;
    if !valid_name(&name)
        || automatic_port(&[])?.is_some()
        || crate::watch::dongle_present(&crate::usb::adapters()?)
    {
        return Err(io::Error::other(
            "select one Wi-Fi station, turn Xax Wi-Fi off and unplug Xbox adapters",
        ));
    }
    let stop = crate::stop_signals()?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    let _reservation = crate::status::Server::bind(&format!("wifi:{name}"))?;
    let mut plan = Plan::inspect(&name, Mode::Share, false)?;
    let ip = gateway(&name)?;
    if !ping(&name, ip)? || stop.load(Ordering::Relaxed) {
        return Err(io::Error::other(
            "preflight stopped or Wi-Fi gateway unavailable",
        ));
    }
    let mut shared = plan.prepare_share(&name)?;
    let trial = Trial {
        name: &name,
        ip,
        link: connection(&Path::new("/sys/class/net").join(&name))?,
        phy: plan.phy,
        channel: plan.scan[0],
        stop: &stop,
    };
    for phase in [Phase::Station, Phase::Ap, Phase::Monitor, Phase::Both] {
        let result = trial.phase(phase, Duration::from_secs(140));
        if let Some(guard) = &mut shared {
            // Missed pings alone don't diagnose a firmware stall. Don't
            // request another roam on a link we couldn't verify.
            guard.session_ended(
                &result,
                result
                    .as_ref()
                    .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut),
            );
        }
        result?;
        roam::wait_for_removal(plan.phy)?;
    }
    if let Some(mut shared) = shared {
        shared.restore()?;
    }
    thread::sleep(Duration::from_secs(2));
    if !ping(&name, ip)? {
        return Err(io::Error::other("Wi-Fi gateway unavailable after shutdown"));
    }
    Ok(())
}

#[test]
fn queue_summaries_only_report_complete_numeric_rows() {
    let input = " queue | hw-queued | head | tail |\n 0 | 1535 | 22 | 23 |\n 1 | 24 | 3 |\n 2 | 127 | 12 | 13 |\n";
    assert_eq!(queue_summary(input), " q0=1535/22/23 q2=127/12/13");
    assert!(queue_summary("unavailable").is_empty());
}
