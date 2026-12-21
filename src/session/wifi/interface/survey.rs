//! Inspect the selected interface and driver without modifying the radio.
use super::*;

// A read-only survey is useful even when this radio already has an active
// session. Only turn it into a startable plan after checking the live link.
pub(super) struct Survey {
    pub(super) nl: Nl80211,
    pub(super) phy: u32,
    pub(super) parent: u32,
    pub(super) station: Vec<u8>,
    pub(super) hardware: Vec<u8>,
    pub(super) tx: TxCapabilities,
    pub(super) policy: RadioPolicy,
    pub(super) current: Option<u32>,
    pub(super) channels: Vec<u8>,
}

impl Survey {
    pub(super) fn read(name: &str, mode: Mode, probe: bool) -> io::Result<Self> {
        let receiver = matches!(mode, Mode::Receiver { .. });
        if !receiver {
            computer(name, mode)?;
        }
        let path = Path::new("/sys/class/net").join(name);
        let parent =
            index(&path).map_err(|e| io::Error::new(e.kind(), format!("interface {name}: {e}")))?;
        let radio = path.join("phy80211");
        let phy = fs::read_to_string(radio.join("index"))
            .map_err(|_| io::Error::other(format!("{name} has no Wi-Fi radio")))?
            .trim()
            .parse()
            .map_err(|_| invalid())?;
        let device = Device::read(&radio.join("device"));
        let driver = device.driver.as_deref().unwrap_or("unknown driver");
        let receiver_policy = match mode {
            Mode::Receiver { ifindex, .. } => Some(device.receiver_policy(parent, ifindex)?),
            _ => None,
        };
        let nl = Nl80211::open()
            .map_err(|e| io::Error::new(e.kind(), format!("nl80211 unavailable: {e}")))?;
        let station = query(&nl, parent)?;
        if number(&station, WIPHY) != Some(phy) {
            return Err(invalid());
        }
        let current = active_frequency(&station, &path)?;
        let hardware = hardware(&nl, phy)?;
        let channels = permitted_channels(&hardware);
        let tx = capabilities::tx_capabilities(&hardware);
        let policy = receiver_policy.unwrap_or_else(|| device.card_policy(tx));
        let survey = Self {
            nl,
            phy,
            parent,
            station,
            hardware,
            tx,
            policy,
            current,
            channels,
        };
        if !receiver || cfg!(xax_wake_lab) {
            session_info!("{name} · phy{phy} · {driver}");
            if probe {
                survey.report(mode);
            }
        }
        survey.support(mode).check()?;
        if !probe && survey.busy(&path, false)? {
            return Err(io::Error::other(
                "another interface is active on this radio",
            ));
        }
        Ok(survey)
    }

    fn busy(&self, path: &Path, report_slots: bool) -> io::Result<bool> {
        let radio = path.join("phy80211");
        // Check only siblings on the selected hardware. A receiver session
        // has no reason to enumerate the computer's other network devices.
        for other in fs::read_dir(radio.join("device/net"))? {
            let p = other?.path();
            if p.file_name() != path.file_name()
                && fs::read_to_string(p.join("phy80211/index"))
                    .is_ok_and(|v| v.trim().parse::<u32>() == Ok(self.phy))
            {
                if fs::read_to_string(p.join("operstate"))?.trim() != "down" {
                    return Ok(true);
                }
                if report_slots && interface_up(&p).unwrap_or(false) {
                    println!(
                        "Another interface is up without carrier and may occupy a radio slot."
                    );
                }
            }
        }
        Ok(false)
    }
}

pub(in crate::session::wifi) fn probe(name: &str, mode: Mode) -> io::Result<()> {
    let survey = Survey::read(name, mode, true)?;
    let path = Path::new("/sys/class/net").join(name);
    if link(&path)? == Link::Blocked {
        println!("Radio blocked. Xax leaves the radio switch unchanged.");
    } else if survey.busy(&path, survey.policy.diagnostics)? {
        println!("Radio already in use. Stop the active session before testing.");
    } else if mode == Mode::Dedicated(None) && survey.current.is_some() {
        println!(
            "Wi-Fi connected. Check the active channel with --share or use a disconnected card."
        );
    } else {
        // IFF_UP can consume a hardware slot even when operstate is down.
        // The kernel decides admission. Never lower a managed interface.
        if survey.policy.diagnostics
            && matches!(mode, Mode::Dedicated(_))
            && survey.current.is_none()
            && interface_up(&path).unwrap_or(false)
        {
            let radio = survey.radio();
            let reason = if radio.support(Mode::Independent, AP, 1) == Sharing::Unsupported {
                "no advertised slot for it alongside the AP and monitor"
            } else {
                "it may still occupy a radio slot"
            };
            println!("Disconnected station is up · {reason}.");
        }
        let mode = if mode == Mode::Share && survey.current.is_none() {
            Mode::Independent
        } else {
            mode
        };
        let plan = survey.plan(name, mode, true)?;
        println!(
            "Channel {} is available. Use test-radio to check the card.",
            plan.scan[0]
        );
    }
    Ok(())
}
