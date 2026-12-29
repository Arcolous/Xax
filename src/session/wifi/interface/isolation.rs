// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Opt-in hardware test. Exercise concurrent roles without a packet socket,
//! controller identity, pairing window, or changes to saved connections.
use super::*;
#[cfg(test)]
use crate::session::wifi::{automatic_port, hardware::queues};
use crate::session::wifi::{
    diagnose::{Evidence, mark},
    nm::nmcli,
};
use std::{
    net::Ipv4Addr,
    process::{Command, Stdio},
};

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

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::session::wifi) enum Phase {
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
    profile: Mac,
    channel: u8,
    separate_station: Option<u8>,
    stop: &'a AtomicBool,
}

impl Trial<'_> {
    fn check(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) || Path::new(crate::power::SLEEP).is_dir() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if connection(&Path::new("/sys/class/net").join(self.name))? != self.link {
            return Err(super::super::station_changed());
        }
        Ok(())
    }

    fn phase(&self, phase: Phase, duration: Duration) -> io::Result<()> {
        self.check()?;
        let mut plan = Plan::inspect(self.name, Mode::Share, true)?;
        plan.use_saved(self.profile)?;
        if plan.parent != self.link.0
            || plan.phy != self.phy
            || plan.roam.is_some()
            || plan.scan[0] != self.channel
            || plan.separate_station != self.separate_station
            || gateway(self.name)? != self.ip
        {
            return Err(super::super::station_changed());
        }
        let monitor = format!("xax{}rx", plan.phy);
        let ap = matches!(phase, Phase::Ap | Phase::Both)
            .then(|| plan.create(plan.ap_role, &format!("xax{}ap", plan.phy), Some(&plan.mac)))
            .transpose()?;
        let observe = matches!(phase, Phase::Monitor | Phase::Both);
        let rx = observe
            .then(|| plan.create(MONITOR, &monitor, None))
            .transpose()?;
        let channels = ap.map(|ap| Channels {
            preference: roam::Preference::default(),
            parent: plan.parent,
            phy: plan.phy,
            ap_role: plan.ap_role,
            station: Station::shared(
                plan.name.clone(),
                rx,
                nm::StationWatch::new(nm::Handoff::Release).with_station(self.separate_station),
            ),
            ap,
            mac: plan.mac,
            channel: Arc::new(Mutex::new(self.channel)),
        });
        let station = || {
            check_station(
                &query(&plan.nl, plan.parent)?,
                Some(frequency(self.separate_station.unwrap_or(self.channel))),
            )
        };
        self.check()?;
        station()?;
        if let Some(channels) = &channels {
            channels.start_ap(&plan.nl, self.channel, false, plan.setup.policy)?;
        }
        let start = Instant::now();
        let mut next = Duration::ZERO;
        let mut misses = 0;
        let mut rx = received(self.name)?;
        let monitor_rx = || if observe { received(&monitor) } else { Ok(0) };
        let mut mon = monitor_rx()?;
        loop {
            self.check()?;
            if let Some(channels) = &channels {
                channels.check(&plan.nl)?;
            } else {
                station()?;
            }
            if start.elapsed() >= next {
                if ping(self.name, self.ip)? {
                    misses = 0;
                } else {
                    misses += 1;
                }
                let now = received(self.name)?;
                let seen = monitor_rx()?;
                mark(Evidence::Isolation {
                    phase,
                    station_rx: now.saturating_sub(rx),
                    monitor_rx: seen.saturating_sub(mon),
                    misses,
                });
                #[cfg(test)]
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
            if start.elapsed() > duration + Duration::from_secs(8) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

// A brief preflight on the live shared channel. A confirmed stall must
// stop the suite, so perform isolation before the controller trial.
pub(in crate::session::wifi) fn compare(
    name: &str,
    plan: &Plan,
    stop: &AtomicBool,
    mut flush: impl FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    let Ok(ip) = gateway(name) else {
        return Ok(false);
    };
    if !ping(name, ip).unwrap_or(false) {
        return Ok(false);
    }
    let trial = Trial {
        name,
        ip,
        link: connection(&Path::new("/sys/class/net").join(name))?,
        phy: plan.phy,
        profile: plan.mac,
        channel: plan.scan[0],
        separate_station: plan.separate_station,
        stop,
    };
    for (phase, label) in [
        (Phase::Station, "1/4  Checking the existing connection"),
        (Phase::Ap, "2/4  Adding the controller network"),
        (Phase::Monitor, "3/4  Checking the monitor interface"),
        (Phase::Both, "4/4  Checking both interfaces together"),
    ] {
        println!("  {label}");
        let result = trial.phase(phase, Duration::from_secs(3));
        let removed = roam::wait_for_removal(plan.phy);
        let written = flush();
        result?;
        removed?;
        written?;
    }
    Ok(true)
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
        profile: plan.mac,
        channel: plan.scan[0],
        separate_station: plan.separate_station,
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
