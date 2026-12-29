// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Inspect the selected interface and driver without modifying the radio.
use super::*;

// Only recheck a failure that occurred before any radio changes and can
// be resolved without a carrier change. Keep the original error for the CLI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::session::wifi) enum Admission {
    Occupied {
        phy: u32,
        busy: bool,
    },
    Channel {
        phy: u32,
        mhz: u32,
        narrow: bool,
        mask: u32,
        access: [ChannelAccess; CHANNELS.len()],
    },
}

#[derive(Debug)]
struct Refusal {
    admission: Admission,
    cause: io::Error,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(f)
    }
}
impl std::error::Error for Refusal {}

impl Admission {
    pub fn from_error(error: &io::Error) -> Option<Self> {
        Some(error.get_ref()?.downcast_ref::<Refusal>()?.admission)
    }

    fn refusal(self, cause: io::Error) -> io::Error {
        io::Error::new(
            cause.kind(),
            Refusal {
                admission: self,
                cause,
            },
        )
    }

    fn channel(phy: u32, station: &[u8], hardware: &[u8]) -> io::Result<Self> {
        let link = station_link(station)?;
        let mhz = number(link, FREQ).filter(|&v| v != 0).ok_or_else(invalid)?;
        if get(link, WIDTH).is_some() && number(link, WIDTH).is_none() {
            return Err(invalid());
        }
        Ok(Self::Channel {
            phy,
            mhz,
            narrow: check_shared_width(link).is_err(),
            mask: combinations::radio_mask(station).ok_or_else(invalid)?,
            // Drivers can update transmit permissions without a roam or
            // carrier transition. Include possible fallback channels too.
            access: CHANNELS.map(|ch| channel_access(hardware, ch)),
        })
    }

    // No scan, interface creation, network manager call or station change.
    pub fn current(self, path: &Path, parent: u32) -> io::Result<Self> {
        match self {
            Self::Occupied { phy, .. } => Ok(Self::Occupied {
                phy,
                busy: busy(path, phy, false)?,
            }),
            Self::Channel { phy, .. } => {
                let nl = Nl80211::open()?;
                let station = query(&nl, parent)?;
                if number(&station, WIPHY) != Some(phy) || number(&station, IFTYPE) != Some(STATION)
                {
                    return Err(invalid());
                }
                let sample = Self::channel(phy, &station, &hardware(&nl, phy)?)?;
                if matches!(sample, Self::Channel { narrow: true, .. }) {
                    return Ok(self);
                }
                Ok(sample)
            }
        }
    }
}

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
            if let Some(warning) = device.monitor_tx_warning() {
                eprintln!("Wi-Fi warning · {warning}.");
            }
            if probe {
                survey.report(mode);
            }
        }
        // A blocked or busy probe can finish before planning. In that case
        // still require hardware support here, including any legal destination.
        if let (Mode::Share, Some(mhz)) = (mode, current) {
            if probe {
                let support = survey.support(mode);
                if support.unavailable().is_some() {
                    support.shared_start(survey.radio(), policy, mhz, || None)?;
                }
            }
        } else {
            survey.support(mode).check()?;
        }
        if !probe && busy(&path, phy, false)? {
            let cause = io::Error::other("another interface is active on this radio");
            return Err(if mode.is_shared() {
                Admission::Occupied { phy, busy: true }.refusal(cause)
            } else {
                cause
            });
        }
        Ok(survey)
    }

    pub(super) fn channel_refusal(&self, cause: io::Error) -> io::Error {
        if !super::super::is_station_change(&cause)
            && matches!(
                cause.kind(),
                io::ErrorKind::Other | io::ErrorKind::Unsupported | io::ErrorKind::NetworkDown
            )
            // Rechecking a read-only refusal doesn't require permission to
            // change roles. Ignore temporary channel limits only for this
            // hardware check. Every new plan enforces the current limits.
            && capabilities::ModeSupport::for_policy(
                Radio { station: &[], channels: &CHANNELS, ..self.radio() }, Mode::Independent, self.policy
            ).check().is_ok()
            && let Ok(channel) = Admission::channel(self.phy, &self.station, &self.hardware)
        {
            channel.refusal(cause)
        } else {
            cause
        }
    }
}

fn busy(path: &Path, phy: u32, report_slots: bool) -> io::Result<bool> {
    let radio = path.join("phy80211");
    // Check only siblings on the selected hardware. A receiver session
    // has no reason to enumerate the computer's other network devices.
    for other in fs::read_dir(radio.join("device/net"))? {
        let p = other?.path();
        if p.file_name() != path.file_name()
            && fs::read_to_string(p.join("phy80211/index"))
                .is_ok_and(|v| v.trim().parse::<u32>() == Ok(phy))
        {
            if fs::read_to_string(p.join("operstate"))?.trim() != "down" {
                return Ok(true);
            }
            if report_slots && interface_up(&p).unwrap_or(false) {
                println!("Another interface is up without carrier and may occupy a radio slot.");
            }
        }
    }
    Ok(false)
}

#[test]
fn standby_uses_only_channel_attributes_that_affect_sharing() {
    let sample = |mhz, width, masks: &[u32]| {
        let mut station = Attributes::default();
        station.number(FREQ, mhz);
        station.number(WIDTH, width);
        for &mask in masks {
            station.number(combinations::VIF_RADIO_MASK, mask);
        }
        Admission::channel(4, station.bytes(), &[])
    };
    let failed = sample(2437, 1, &[]).unwrap();
    assert_eq!(failed, sample(2437, 3, &[0]).unwrap());
    assert_ne!(failed, sample(2437, 6, &[]).unwrap());
    assert_ne!(failed, sample(2437, 1, &[1]).unwrap());
    assert_ne!(failed, sample(5180, 1, &[]).unwrap());
    assert!(sample(0, 1, &[]).is_err());
    assert!(sample(2437, 1, &[1, 2]).is_err());
}

#[test]
fn standby_detects_permission_changes_without_a_carrier_or_frequency_change() {
    let mut station = Attributes::default();
    station.number(FREQ, frequency(149));
    let sample = |flags: &[u16], fallback| {
        let mut phy = Attributes::default();
        tests::add_channel(&mut phy, 149, flags);
        if fallback {
            tests::add_channel(&mut phy, 6, &[]);
        }
        Admission::channel(4, station.bytes(), phy.bytes()).unwrap()
    };
    let failed = sample(&[3], false);
    assert_ne!(failed, sample(&[], false));
    assert_ne!(failed, sample(&[3], true));
    assert_eq!(failed, sample(&[3], false));
}

pub(in crate::session::wifi) fn probe(name: &str, mode: Mode) -> io::Result<()> {
    let survey = Survey::read(name, mode, true)?;
    let path = Path::new("/sys/class/net").join(name);
    if link(&path)? == Link::Blocked {
        println!("Radio blocked. Xax leaves the radio switch unchanged.");
    } else if busy(&path, survey.phy, survey.policy.diagnostics)? {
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
