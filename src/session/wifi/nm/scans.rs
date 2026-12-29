// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! NetworkManager can scan for over ten seconds on a disconnected
//! station. Borrow only that station, only while a controller is live
//! and a separate physical Ethernet link carries the default route.
use super::super::netlink::{Attributes, Nl80211};
use super::{Pause, StationWatch, interface, nmcli, reset_available};
use std::time::{Duration, Instant};
use std::{fs, io, path::Path, sync::atomic::Ordering};

fn default_route(routes: &str) -> Option<&str> {
    let mut names = routes.lines().skip(1).filter_map(|line| {
        let mut fields = line.split_whitespace();
        let name = fields.next()?;
        let destination = fields.next()?;
        let flags = u32::from_str_radix(fields.nth(1)?, 16).ok()?;
        let mask = fields.nth(3)?;
        (destination == "00000000" && mask == "00000000" && flags & 0x201 == 1).then_some(name)
    });
    let name = names.next()?;
    (names.next().is_none() && interface::valid_name(name)).then_some(name)
}

fn wired_route() -> Option<String> {
    let routes = fs::read_to_string("/proc/net/route").ok()?;
    let name = default_route(&routes)?;
    let net = Path::new("/sys/class/net").join(name);
    (net.join("device").is_dir()
        && !net.join("phy80211").try_exists().ok()?
        && fs::read_to_string(net.join("carrier")).ok()?.trim() == "1"
        && fs::read_to_string(net.join("operstate")).ok()?.trim() == "up")
        .then(|| name.to_owned())
}

#[derive(Default)]
pub(in crate::session::wifi) struct OfflineScans<'a> {
    held: Option<(String, Pause<'a>)>,
    attempted: bool,
    last_active: Option<Instant>,
}

impl<'a> OfflineScans<'a> {
    pub fn update(
        &mut self,
        watch: &StationWatch,
        name: &'a str,
        parent: u32,
        phy: u32,
        setup: bool,
    ) {
        let active = setup || watch.live_channel().is_some();
        let now = Instant::now();
        if active {
            self.last_active = Some(now);
        }
        // Hold through an immediate setup retry rather than starting a
        // new scan at the first disconnect. Ethernet loss overrides this.
        let live = self
            .last_active
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(5))
            && !Path::new(crate::power::SLEEP).exists();
        let state = watch.state.device.load(Ordering::Acquire);
        if let Some((wired, _)) = &self.held {
            // An external 'managed reset' also releases the hold. Never
            // fight a user's decision to reconnect during this game.
            if !live || state != 10 || wired_route().as_ref() != Some(wired) {
                self.held.take();
            }
        }
        if !live {
            self.attempted = false;
        } else if active && state == 30 && !self.attempted {
            self.attempted = true;
            if let Err(e) = self.acquire(watch, name, parent, phy) {
                eprintln!("Leaving disconnected Wi-Fi scans enabled ({e}).");
            }
        }
    }

    fn acquire(
        &mut self,
        watch: &StationWatch,
        name: &'a str,
        parent: u32,
        phy: u32,
    ) -> io::Result<()> {
        let Some(wired) = wired_route() else {
            return Ok(());
        };
        if wired == name || !reset_available()? {
            return Ok(());
        }
        let properties = nmcli(&["-g", "GENERAL.TYPE,GENERAL.STATE", "device", "show", &wired])?;
        let mut values = properties.lines();
        if values.next() != Some("ethernet")
            || values.next().and_then(|s| s.split_whitespace().next()) != Some("100")
            || watch.state.device.load(Ordering::Acquire) != 30
            || wired_route().as_ref() != Some(&wired)
        {
            return Ok(());
        }
        // Pause checks carrier, device state and identity again. The
        // subscription must accept only our own 30 -> 10 transition.
        watch.state.pausing.store(true, Ordering::Release);
        let pause = match Pause::start(name, parent, phy) {
            Ok(pause) => pause,
            Err(e) => {
                watch.state.pausing.store(false, Ordering::Release);
                return Err(e);
            }
        };
        // A driver may keep a scan running even after NM released
        // the device. One request on this idle station only. Failure
        // leaves deferral in place, without polling or retrying.
        if wired_route().as_ref() != Some(&wired) {
            return Ok(());
        }
        if finish_scan(name, parent, phy).is_ok() {
            println!("Requested an end to the outstanding disconnected Wi-Fi scan.");
        }
        println!(
            "Deferred disconnected Wi-Fi scans during play on Ethernet. To resume, run sudo nmcli device set {name} managed reset"
        );
        self.held = Some((wired, pause));
        Ok(())
    }
}

fn finish_scan(name: &str, parent: u32, phy: u32) -> io::Result<()> {
    const ABORT_SCAN: u8 = 114; // NL80211_CMD_ABORT_SCAN
    // Some drivers apply this command to the entire PHY. Leave other
    // station interfaces and their network searches alone.
    for entry in fs::read_dir("/sys/class/net")? {
        let entry = entry?;
        if entry.file_name() == name
            || entry.file_name() == format!("xax{phy}ap").as_str()
            || entry.file_name() == format!("xax{phy}rx").as_str()
        {
            continue;
        }
        let index = entry.path().join("phy80211/index");
        if index.try_exists()? && fs::read_to_string(index)?.trim().parse() == Ok(phy) {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
    }
    let nl = Nl80211::open()?;
    if super::state(name)? != 10
        || !super::same_station(&Path::new("/sys/class/net").join(name), parent, Some(phy))?
    {
        return Err(io::ErrorKind::ResourceBusy.into());
    }
    interface::check_idle_station(parent, phy)?;
    let mut attrs = Attributes::default();
    attrs.number(interface::IFINDEX, parent);
    nl.apply(ABORT_SCAN, &attrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unambiguous_up_default_route_can_permit_a_pause() {
        let wired = "eno1 00000000 C0A80101 0003 0 0 100 00000000 0 0 0";
        let local = "eno1 0000A8C0 00000000 0001 0 0 100 0000FFFF 0 0 0";
        let read = |rows: &str| default_route(&format!("Header\n{rows}")).map(str::to_owned);
        assert_eq!(read(&format!("{wired}\n{local}")).as_deref(), Some("eno1"));
        assert_eq!(read(local), None);
        assert_eq!(read(&format!("{wired}\n{wired}")), None);
        for bad in ["0000", "0201", "0203", "invalid"] {
            assert_eq!(read(&wired.replace("0003", bad)), None);
        }
        assert_eq!(read(&wired.replace("eno1", "../wlan0")), None);
    }
}
