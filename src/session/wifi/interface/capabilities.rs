// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Separate advertised radio capabilities from connection readiness and
//! from what a particular firmware actually does while the host sleeps.
use super::*;
use crate::power;

pub(super) const SUPPORTED_COMMANDS: u16 = 50;
const SUPPORT_AP_UAPSD: u16 = 130;
const BSS_PARAM: u16 = 341;

// Merge command attributes from all parts of a split wiphy dump.
pub(super) fn supports_command(data: &[u8], command: u8) -> bool {
    values(data, SUPPORTED_COMMANDS)
        .flat_map(attributes)
        .any(|(_, entry)| entry == u32::from(command).to_ne_bytes())
}

// Read the complete split dump once for vendor policy, pairing and reports.
pub(super) fn tx_capabilities(data: &[u8]) -> TxCapabilities {
    let stereo_rates = if get(data, CONTROL_PORT_ETHERTYPE) == Some(&[]) {
        advertised_rate(data, STEREO_RATE).map(Option::unwrap_or_default)
    } else {
        [false; 2]
    };
    TxCapabilities {
        // NEW_STATION covers station operations. DEL_STATION has no
        // separate entry in the supported command dump.
        new_station: supports_command(data, NEW_STATION),
        ap_uapsd: get(data, SUPPORT_AP_UAPSD) == Some(&[]),
        basic_rates: advertised_rate(data, SETUP_RATE).map(Option::unwrap_or_default),
        stereo_rates,
        stereo_18_5ghz: stereo_rates[1] && advertised_rate(data, LOWER_RATE)[1] == Some(true),
        stereo_36_5ghz: stereo_rates[1] && advertised_rate(data, HIGHER_RATE)[1] == Some(true),
        stereo_54_5ghz: stereo_rates[1] && advertised_rate(data, HIGHEST_RATE)[1] == Some(true),
    }
}

// Wiphy dumps can split a band's rates and frequencies across messages.
// NL80211_BAND_ATTR_RATES / NL80211_BITRATE_ATTR_RATE uses 100 kb/s units.
// There is no capability bit guaranteeing monitor TX for this subtype.
pub(super) fn advertised_rate(data: &[u8], rate: u8) -> [Option<bool>; 2] {
    let mut rates = [None; 2]; // NL80211_BAND_2GHZ, NL80211_BAND_5GHZ
    for (band, info) in values(data, BANDS).flat_map(attributes) {
        let Some(available) = rates.get_mut(usize::from(band)) else {
            continue;
        };
        for (_, entry) in values(info, 2).flat_map(attributes) {
            if let Some(value) = number(entry, 1) {
                *available.get_or_insert(false) |= value == u32::from(rate) * 5;
            }
        }
    }
    rates
}

// Older kernels omit this list. SET_BSS alone does not guarantee that
// the driver can change the basic rate set.
pub(super) fn basic_rates_writable(data: &[u8]) -> Option<bool> {
    let mut lists = values(data, BSS_PARAM).peekable();
    lists.peek()?;
    Some(
        lists
            .flat_map(|list| values(list, BASIC_RATES))
            .any(|flag| flag.is_empty()),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SharedStart {
    Current(u32),
    Separate { station: u8, xbox: u8 },
    Roam(Vec<roam::Channel>),
}

impl Radio<'_> {
    pub(super) fn audio_split_channel(self, station: u8, xbox: u8) -> bool {
        super::super::audio_channels::outside_station_block(station, xbox)
            && self.channels.contains(&xbox)
            && self.audio_split_supported(station)
    }

    // A trial needs a legal shared fallback on the original primary.
    // Require an unambiguous 20/40/80 MHz station and a second GO
    // context with no beacon interval restriction. Do not infer that
    // two per-radio combinations can be used simultaneously.
    pub(super) fn audio_split_supported(self, station: u8) -> bool {
        self.channels.contains(&station)
            && get(self.station, MLO_LINKS).is_none()
            && number(self.station, FREQ) == Some(frequency(station))
            && matches!(number(self.station, WIDTH), Some(0..=3))
            && !self.multi()
            && self.concurrent(P2P_GO)
            && ModeSupport::for_role(self, Mode::Share, P2P_GO)
                .check()
                .is_ok()
    }

    // An existing 5 GHz station can stay on a NO_IR channel. Only a GO
    // with two independent channel contexts may start elsewhere. Apply
    // the same hardware exclusions as a live two-channel handoff.
    pub(super) fn separate_channel(self, station: u8, sharing: SharedRole) -> Option<u8> {
        if station < 36
            || channel_access(self.data, station) != ChannelAccess::StationOnly
            || !matches!(self.handoff(P2P_GO, sharing), nm::Handoff::Separate(_))
        {
            return None;
        }
        ModeSupport::for_role(self, Mode::Share, P2P_GO)
            .check()
            .ok()?;
        preferred_channel(self.channels, None).ok()
    }
}

#[derive(Clone, Copy)]
pub(super) struct ModeSupport {
    pub(super) role: u32,
    advertised: bool,
    monitor: bool,
    missing_reply: Option<&'static str>,
    pub(super) combination: Sharing,
    missing_command: Option<&'static str>,
    channels: bool,
}

impl ModeSupport {
    // A dedicated card may support the Xbox management types only
    // through a group owner. Receivers always require a conventional AP.
    pub(super) fn for_policy(radio: Radio<'_>, mode: Mode, policy: RadioPolicy) -> Self {
        let primary = ModeSupport::read(radio, mode, policy.shared_role);
        if matches!(mode, Mode::Dedicated(_))
            && policy.adapt.for_mode(mode).role
            && primary.unavailable().is_some()
        {
            let go = ModeSupport::for_role(radio, mode, P2P_GO);
            if go.unavailable().is_none() {
                return go;
            }
        }
        primary
    }

    pub(super) fn read(radio: Radio<'_>, mode: Mode, sharing: SharedRole) -> Self {
        // A required GO must pass every check before we can share.
        if mode.is_shared() && matches!(sharing, SharedRole::RequireGroupOwner(_)) {
            return Self::for_role(radio, mode, P2P_GO);
        }
        let ap = Self::for_role(radio, mode, AP);
        if !mode.is_shared() || !radio.advertises(P2P_GO) {
            return ap;
        }
        // Prefer an unrestricted second channel context when only a group
        // owner has one. Share the station's primary whenever permitted.
        let go = Self::for_role(radio, mode, P2P_GO);
        if go.unavailable().is_none() && (ap.unavailable().is_some() || radio.prefers_go(mode)) {
            go
        } else {
            ap
        }
    }

    pub(super) fn for_role(radio: Radio<'_>, mode: Mode, role: u32) -> Self {
        // A split dump can repeat a list. Merge permissions within the
        // chosen role only, never across AP and P2P-GO.
        let missing_reply = [
            (0x10_u16, "missing association response TX"),
            (0x30, "missing reassociation response TX"),
            (0x50, "missing probe response TX"),
            (0x70, "missing Xbox pairing and encryption reply TX"),
            (0xa0, "missing disassociation TX"),
        ]
        .into_iter()
        .find_map(|(frame, reason)| {
            let allowed = values(radio.data, TX_FRAME_TYPES)
                .flat_map(|list| values(list, role as u16))
                .flat_map(|types| values(types, FRAME_TYPE))
                .any(|bytes| bytes == frame.to_ne_bytes());
            (!allowed).then_some(reason)
        });
        let missing_command = if get(radio.data, SUPPORTED_COMMANDS).is_some() {
            [
                (NEW_INTERFACE, "driver lacks NEW_INTERFACE"),
                (START_AP, "driver lacks START_AP"),
                (SET_BSS, "driver lacks SET_BSS"),
                (netlink::FRAME, "driver lacks FRAME for management TX"),
            ]
            .into_iter()
            .find_map(|(cmd, reason)| (!supports_command(radio.data, cmd)).then_some(reason))
        } else {
            None
        };
        Self {
            role,
            missing_command,
            advertised: radio.advertises(role),
            // SOFTWARE only discounts slots. Drivers can disable monitor
            // mode while still listing it in SOFTWARE.
            monitor: radio.advertises(MONITOR),
            missing_reply,
            combination: radio.support(mode, role, 1),
            channels: !radio.channels.is_empty(),
        }
    }

    // A split radio can reject the current 2.4 GHz combination while
    // supporting the same station and Xbox interfaces at the destination.
    // Never relax a device-specific policy or move away from 5 GHz.
    pub(super) fn shared_start(
        self,
        radio: Radio<'_>,
        policy: RadioPolicy,
        mhz: u32,
        interval: impl FnOnce() -> Option<u16>,
    ) -> io::Result<SharedStart> {
        check_shared_width(station_link(radio.station)?)?;
        if let Some(station) = xbox_channel(mhz)
            && let Some(xbox) = radio.separate_channel(station, policy.shared_role)
        {
            return Ok(SharedStart::Separate { station, xbox });
        }
        let low = matches!(mhz, 2400..=2500);
        let required = matches!(mhz, 5925..=7125)
            || (low && xbox_channel(mhz).is_none_or(|ch| !radio.channels.contains(&ch)));
        let direct = self.check().and_then(|()| {
            if required {
                Ok(None)
            } else {
                self.shared_role(radio, interval).map(Some)
            }
        });
        let rejection = match direct {
            Ok(Some(role)) => return Ok(SharedStart::Current(role)),
            Ok(None) => None,
            Err(e) if low && policy.adapt.for_mode(Mode::Share).role => Some(e),
            Err(e) => return Err(e),
        };
        let choices = Self::roam_channels(radio, policy.shared_role);
        if choices.is_empty() {
            return Err(rejection.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no permitted 5 GHz channel supports sharing. Wi-Fi was left unchanged",
                )
            }));
        }
        Ok(SharedStart::Roam(choices))
    }

    // A destination can be served by a different physical radio from
    // another candidate. Decide its roles before ranking network signals.
    pub(super) fn roam_channels(radio: Radio<'_>, sharing: SharedRole) -> Vec<roam::Channel> {
        radio
            .channels
            .iter()
            .copied()
            .filter(|&ch| ch >= 36)
            .filter_map(|channel| {
                let view = Radio {
                    channels: std::slice::from_ref(&channel),
                    ..radio
                };
                // Evaluate the candidate channel, not the station's current
                // 2.4 GHz channel. Independent uses the same station + AP +
                // monitor limits without filtering to the current frequency.
                let support = Self::read(view, Mode::Independent, sharing);
                support.check().ok()?;
                // Keep a mandatory GO through the post-roam interval check.
                let independent = if matches!(sharing, SharedRole::RequireGroupOwner(_))
                    || support.combination == Sharing::Supported
                {
                    Some(support.role)
                } else {
                    support.independent_go(view, Mode::Independent)
                };
                Some(roam::Channel {
                    channel,
                    role: support.role,
                    independent,
                })
            })
            .collect()
    }

    fn independent_go(self, radio: Radio<'_>, mode: Mode) -> Option<u32> {
        if self.role != AP {
            return None;
        }
        let go = Self::for_role(radio, mode, P2P_GO);
        (go.unavailable().is_none() && go.combination == Sharing::Supported).then_some(P2P_GO)
    }

    // Only switch an AP with a known beacon mismatch. A mandatory GO
    // never falls back to a conventional AP.
    pub(super) fn shared_role(
        self,
        radio: Radio<'_>,
        interval: impl FnOnce() -> Option<u16>,
    ) -> io::Result<u32> {
        let tu = (self.combination == Sharing::MatchBeacon)
            .then(interval)
            .flatten();
        if tu.is_some_and(|v| v != XBOX_BEACON_TU)
            && let Some(role) = self.independent_go(radio, Mode::Share)
        {
            check_shared_width(station_link(radio.station)?)?;
            return Ok(role);
        }
        self.combination.check(radio.station, || tu)?;
        Ok(self.role)
    }

    pub(super) fn unavailable(self) -> Option<&'static str> {
        if self.role == P2P_GO && !self.advertised {
            Some("missing Wi-Fi Direct group owner required for safe sharing")
        } else if !self.advertised {
            Some("missing access point mode")
        } else if !self.monitor {
            Some("missing monitor mode")
        } else if let Some(reason) = self.missing_command.or(self.missing_reply) {
            Some(reason)
        } else if !self.channels {
            Some("no permitted Xbox channels")
        } else if self.combination == Sharing::Unsupported {
            Some("unsupported interface combination on the selected channels")
        } else {
            None
        }
    }

    fn describe(self) -> String {
        if let Some(reason) = self.unavailable() {
            return format!("Unavailable ({reason})");
        }
        let role = if self.role == P2P_GO { "P2P-GO" } else { "AP" };
        let limit = if self.combination == Sharing::MatchBeacon {
            ", requires matching beacon intervals"
        } else {
            ""
        };
        format!("Available ({role}{limit})")
    }

    pub(super) fn check(self) -> io::Result<()> {
        match self.unavailable() {
            Some(reason) => Err(io::Error::new(io::ErrorKind::Unsupported, reason)),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
struct Wake {
    trigger: Option<wow::Trigger>,
    hardware: Option<bool>,
    shared: bool,
    roaming: bool,
}

impl Wake {
    fn read(data: &[u8], phy: u32, mode: Mode, roaming: bool) -> Self {
        Self {
            trigger: wow::trigger(data),
            hardware: wow::wake_device(phy)
                .and_then(|device| power::wake_policy(&device))
                .ok()
                .flatten(),
            shared: mode.is_shared(),
            roaming,
        }
    }

    fn eligible(self, support: ModeSupport) -> Result<wow::Trigger, &'static str> {
        if let Some(reason) = support.unavailable() {
            return Err(reason);
        }
        if support.role != AP {
            return Err("shared mode uses Wi-Fi Direct (P2P-GO), wake needs a real AP");
        }
        if self.roaming {
            return Err("wake cannot keep a temporary 6 GHz roam across sleep");
        }
        self.hardware.ok_or("no readable device wake policy")?;
        let trigger = self.trigger.ok_or("no usable WoWLAN trigger")?;
        if self.shared && trigger == wow::Trigger::Disconnect {
            return Err("disconnect wake could wake the PC on station loss");
        }
        Ok(trigger)
    }
}

impl Survey {
    pub(super) fn radio(&self) -> Radio<'_> {
        Radio {
            data: &self.hardware,
            station: &self.station,
            channels: &self.channels,
        }
    }

    pub(super) fn support(&self, mode: Mode) -> ModeSupport {
        ModeSupport::for_policy(self.radio(), mode, self.policy)
    }

    fn wake(&self, mode: Mode) -> Wake {
        Wake::read(
            &self.hardware,
            self.phy,
            mode,
            mode == Mode::Share && matches!(self.current, Some(5925..=7125)),
        )
    }

    // A dedicated probe describes the card after disconnecting. A shared
    // wake attempt has to work on the station's current primary channel.
    fn wake_trigger(
        &self,
        mode: Mode,
        wake: Wake,
        support: ModeSupport,
    ) -> io::Result<wow::Trigger> {
        if mode.is_shared() && self.current.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "shared wake requires an active Wi-Fi connection",
            ));
        }
        let trigger = wake
            .eligible(support)
            .map_err(|reason| io::Error::new(io::ErrorKind::Unsupported, reason))?;
        if mode == Mode::Share {
            check_channel(mode, self.current, &self.channels)?;
            support.combination.check(&self.station, || {
                health::station_interval(&self.nl, self.parent)
            })?;
        } else {
            check_channel(mode, None, &self.channels)?;
        }
        Ok(trigger)
    }

    pub(super) fn report(&self, mode: Mode) {
        let data = &self.hardware;
        let mut channels = self.channels.clone();
        channels.sort_unstable();
        let dedicated = self.support(if mode.is_shared() {
            Mode::Dedicated(None)
        } else {
            mode
        });
        let shared = self.support(Mode::Share);
        if let SharedRole::RequireGroupOwner(model) = self.policy.shared_role {
            println!(
                "  {model:<16} Shared mode requires P2P-GO to avoid conventional AP reception stalls"
            );
        }
        let selected = if mode.is_shared() { shared } else { dedicated };
        println!(
            "  AP {} · monitor {} · AP management TX {} · Xbox channels {channels:?}",
            dedicated.advertised,
            dedicated.monitor,
            dedicated.missing_reply.is_none()
        );
        let yes_no = |value| match value {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        let [low, high] = advertised_rate(data, SETUP_RATE).map(yes_no);
        println!(
            "  6 Mb/s            2.4 GHz {low} · 5 GHz {high} · writable basic rates {}",
            yes_no(basic_rates_writable(data))
        );
        println!(
            "  Driver queues     AP U-APSD {} · station creation {}",
            self.tx.ap_uapsd, self.tx.new_station
        );
        println!("  Dedicated mode    {}", dedicated.describe());
        if mode == Mode::Share
            && matches!(self.current, Some(2400..=2500))
            && shared.unavailable().is_some()
            && self.policy.adapt.for_mode(mode).role
        {
            println!("  Current channel   {}", shared.describe());
            let choices = ModeSupport::roam_channels(self.radio(), self.policy.shared_role);
            let permitted: Vec<_> = choices.iter().map(|c| c.channel).collect();
            println!("  5 GHz candidates  {permitted:?} before network and beacon checks");
        } else {
            println!("  Shared mode       {}", shared.describe());
        }
        if selected.unavailable().is_none() {
            if mode == Mode::Share && matches!(self.current, Some(2400..=2500 | 5925..=7125)) {
                channels = ModeSupport::roam_channels(self.radio(), self.policy.shared_role)
                    .into_iter()
                    .map(|choice| choice.channel)
                    .collect();
                channels.sort_unstable();
                println!("  5 GHz candidates  {channels:?} before network and beacon checks");
            } else if self.radio().multi() {
                channels = self.radio().available(mode, selected.role);
                channels.sort_unstable();
                println!("  Selected mode     {channels:?} after per-radio limits");
            }
            let policy = match mode {
                Mode::Share if self.current.is_some() => {
                    "Prefer 5 GHz on the current network · passive optimization"
                }
                Mode::Share | Mode::Independent => {
                    "Independent while disconnected · Ethernet can allow scan deferral"
                }
                Mode::Dedicated(Some(_)) => "Fixed by --channel",
                _ if channels.len() == 1 => "One permitted Xbox channel",
                _ => "Automatic scanning and optimization",
            };
            println!("  Channel policy    {policy}");
            let [low, high] = self.tx.basic_rates;
            let eligible = [
                low && channels.iter().any(|&ch| ch <= 11),
                high && channels.iter().any(|&ch| ch > 11),
            ];
            let retry = match eligible {
                [true, true] => "6 Mb/s monitor retry eligible on both bands",
                [true, false] => "6 Mb/s monitor retry eligible on 2.4 GHz",
                [false, true] => "6 Mb/s monitor retry eligible on 5 GHz",
                _ => "AP replies only",
            };
            let station = if eligible.contains(&true) && self.tx.new_station {
                "temporary station eligible at 6 Mb/s"
            } else {
                "no temporary station"
            };
            println!("  Pairing           {retry} · {station} · needs a live test");
            if self.policy.delivery == ControllerDelivery::DriverUapsd {
                println!("  Controller TX     U-APSD on the Xbox AP · driver-selected rates");
            } else if self.policy.driver_rate {
                println!("  Controller TX     Host replies · driver-selected rates");
            } else if self.policy.adapt.for_mode(mode).delivery {
                let fallback = if self.tx.can_use_uapsd() {
                    " · U-APSD eligible on reconnect"
                } else {
                    ""
                };
                println!("  Controller TX     Host replies · adaptive setup rates{fallback}");
            } else {
                println!("  Controller TX     Host replies · requested rates");
            }
        }
        let wake = self.wake(mode);
        let label = if wake.shared { "shared" } else { "dedicated" };
        println!("Wake from suspend ({label})");
        if let Some(trigger) = wake.trigger {
            println!("  WoWLAN            Available ({trigger})");
            match wow::idle(&self.nl, self.phy) {
                Ok(true) => println!("  Current policy    Off"),
                Ok(false) => {
                    println!("  Current policy    Already set, Xax will leave it untouched")
                }
                Err(e) => println!("  Current policy    Unknown ({e})"),
            }
        } else {
            println!(
                "  WoWLAN            {} · no usable trigger",
                wake_support(data)
            );
        }
        println!(
            "  Hardware wake     {}",
            match wake.hardware {
                Some(true) => "Available (enabled)",
                Some(false) => "Available (disabled)",
                None => "Unavailable or unreadable",
            }
        );
        match self.wake_trigger(mode, wake, selected) {
            Ok(_) => println!("  Association wake  {}", self.policy.wake_hint),
            Err(reason) => println!("  Association wake  Unavailable ({reason})"),
        }
        println!("  Physical test     Unverified");
    }

    pub(super) fn request_wake(&self, mode: Mode) -> io::Result<wow::Trigger> {
        if matches!(mode, Mode::Receiver { .. }) {
            return Err(invalid());
        }
        let support = self.support(mode);
        let trigger = self.wake_trigger(mode, self.wake(mode), support)?;
        if !wow::idle(&self.nl, self.phy)? {
            return Err(io::Error::other(
                "WoWLAN already configured, leaving it untouched",
            ));
        }
        Ok(trigger)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{add_channel, combination, profile, radio};
    use super::*;
    use crate::session::wifi::hardware::tests::mt7922_card;
    use wow::Trigger::{Disconnect, Magic};

    const DEDICATED: Mode = Mode::Dedicated(None);
    const WAKE: Wake = Wake {
        trigger: Some(Magic),
        hardware: Some(false),
        shared: false,
        roaming: false,
    };

    #[test]
    fn pairing_retry_requires_the_basic_rate_on_the_final_band() {
        use crate::session::wifi::pairing::Support;
        fn band(data: &mut Attributes, band: u16, bitrate: u32) {
            let mut entry = Attributes::default();
            entry.number(1, bitrate);
            let mut rates = Attributes::default();
            rates.put(0, entry.bytes());
            let mut info = Attributes::default();
            info.put(2 | 0x8000, rates.bytes());
            let mut bands = Attributes::default();
            bands.put(band, info.bytes());
            data.put(BANDS, bands.bytes());
        }
        let mut phy = Attributes::default();
        assert_eq!(tx_capabilities(phy.bytes()).basic_rates, [false, false]);
        assert_eq!(advertised_rate(phy.bytes(), SETUP_RATE), [None, None]);
        band(&mut phy, 0, 10);
        band(&mut phy, 3, 60); // 6 GHz is not an Xbox channel
        assert_eq!(tx_capabilities(phy.bytes()).basic_rates, [false, false]);
        assert_eq!(
            advertised_rate(phy.bytes(), SETUP_RATE),
            [Some(false), None]
        );
        band(&mut phy, 1, 60);
        band(&mut phy, 1, 120);
        band(&mut phy, 1, 240);
        band(&mut phy, 3, 240);
        assert_eq!(tx_capabilities(phy.bytes()).stereo_rates, [false; 2]);
        let mut invalid = Attributes::default();
        invalid.number(CONTROL_PORT_ETHERTYPE, 1);
        let malformed = [phy.bytes(), invalid.bytes()].concat();
        assert_eq!(tx_capabilities(&malformed).stereo_rates, [false; 2]);
        phy.put(CONTROL_PORT_ETHERTYPE, &[]);
        let tx = tx_capabilities(phy.bytes());
        assert_eq!(
            advertised_rate(phy.bytes(), SETUP_RATE),
            [Some(false), Some(true)]
        );
        assert_eq!(tx.stereo_rates, [false, true]);
        assert!(!tx.stereo_18_5ghz);
        band(&mut phy, 0, 180);
        assert!(!tx_capabilities(phy.bytes()).stereo_18_5ghz);
        band(&mut phy, 1, 180);
        assert!(tx_capabilities(phy.bytes()).stereo_18_5ghz);
        assert!(!tx.stereo_36_5ghz);
        band(&mut phy, 0, 360);
        assert!(!tx_capabilities(phy.bytes()).stereo_36_5ghz);
        band(&mut phy, 1, 360);
        assert!(tx_capabilities(phy.bytes()).stereo_36_5ghz);
        band(&mut phy, 0, 540);
        assert!(!tx_capabilities(phy.bytes()).stereo_54_5ghz);
        band(&mut phy, 1, 540);
        assert!(tx_capabilities(phy.bytes()).stereo_54_5ghz);
        assert_eq!(
            Support::select(DEDICATED, tx)[pairing::band(6)],
            Support::ApOnly
        );
        assert_eq!(
            Support::select(Mode::Share, tx)[pairing::band(161)],
            Support::MonitorRetry
        );
        band(&mut phy, 0, 60);
        band(&mut phy, 0, 240);
        let tx = tx_capabilities(phy.bytes());
        assert_eq!(tx.stereo_rates, [true, true]);
        assert_eq!(
            Support::select(DEDICATED, tx)[pairing::band(6)],
            Support::MonitorRetry
        );
        let receiver = Mode::Receiver {
            ifindex: 2,
            resume: None,
        };
        assert_eq!(
            Support::select(
                receiver,
                TxCapabilities {
                    new_station: true,
                    ..tx
                }
            )[pairing::band(36)],
            Support::Receiver
        );
    }

    #[test]
    fn intel_controller_delivery_requires_new_station_and_ap_uapsd() {
        let mut phy = Attributes::default();
        let policy = |driver: &str, phy: &Attributes| {
            Device {
                driver: Some(driver.into()),
                ..Device::default()
            }
            .card_policy(tx_capabilities(phy.bytes()))
        };
        let intel =
            |phy: &Attributes| policy("iwlwifi", phy).delivery == ControllerDelivery::DriverUapsd;
        let mut commands = Attributes::default();
        commands.number(1, u32::from(NEW_STATION));
        phy.put(SUPPORTED_COMMANDS, commands.bytes());
        assert!(!intel(&phy));
        let mut malformed = Attributes::default();
        malformed.put(SUPPORTED_COMMANDS, commands.bytes());
        malformed.number(SUPPORT_AP_UAPSD, 1);
        assert!(!intel(&malformed));
        let mut flag_only = Attributes::default();
        flag_only.put(SUPPORT_AP_UAPSD, &[]);
        assert!(!intel(&flag_only));
        phy.put(SUPPORT_AP_UAPSD, &[]);
        assert!(intel(&phy));
        assert_eq!(
            policy("iwlwifi", &phy),
            RadioPolicy {
                delivery: ControllerDelivery::DriverUapsd,
                driver_rate: true,
                lower_idle_station: false,
                ..RadioPolicy::CARD
            }
        );
        for driver in ["mt7921e", "mt76x2u", "rtw89", "unknown driver"] {
            assert_eq!(
                policy(driver, &phy).delivery,
                ControllerDelivery::HostManaged
            );
        }
    }

    #[test]
    fn intel_report_matches_delivery_for_split_capabilities() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-intel-XXXXXX")?;
        std::os::unix::fs::symlink("../../drivers/iwlwifi", dir.join("driver"))?;
        let mut phy = Attributes::default();
        let mut first = Attributes::default();
        first.number(1, u32::from(START_AP));
        phy.put(SUPPORTED_COMMANDS, first.bytes());
        phy.put(SUPPORT_AP_UAPSD, &[]);
        for enabled in [false, true] {
            if enabled {
                let mut second = Attributes::default();
                second.number(2, u32::from(NEW_STATION));
                phy.put(SUPPORTED_COMMANDS | 0x8000, second.bytes());
            }
            let report = report::build(profile(phy.bytes()), &dir);
            assert_eq!(report["new_station"], enabled);
            assert_eq!(report["ap_uapsd"], true);
            assert_eq!(report["controller_uapsd"], enabled);
            let policy = Device::read(&dir).card_policy(tx_capabilities(phy.bytes()));
            assert_eq!(policy.delivery == ControllerDelivery::DriverUapsd, enabled);
            assert_eq!(policy.shared_role, SharedRole::Automatic);
        }
        fs::remove_dir_all(dir)
    }

    #[test]
    fn report_separates_monitor_tx_basic_rate_control_and_driver_queues() -> io::Result<()> {
        let dir = nix::unistd::mkdtemp("/tmp/xax-monitor-XXXXXX")?;
        std::os::unix::fs::symlink("../../drivers/brcmfmac", dir.join("driver"))?;
        let mut phy = advertise(radio(&[], true), &[AP, MONITOR], None);
        let read = |phy: &Attributes| report::build(profile(phy.bytes()), &dir);
        let missing = read(&phy);
        assert_eq!(missing["monitor"], true);
        assert!(
            missing["monitor_tx_warning"]
                .as_str()
                .unwrap()
                .contains("discards monitor")
        );
        assert_eq!(missing["basic_rates_writable"], serde_json::Value::Null);
        assert_eq!(
            missing["basic_6mbps"],
            serde_json::json!({"2.4GHz": null, "5GHz": null})
        );
        let mut list = Attributes::default();
        list.put(96, &[]); // AP isolation only
        phy.put(BSS_PARAM | 0x8000, list.bytes());
        assert_eq!(read(&phy)["basic_rates_writable"], false);
        let mut commands = Attributes::default();
        commands.number(1, u32::from(NEW_STATION));
        commands.number(2, u32::from(SET_BSS));
        phy.put(SUPPORTED_COMMANDS, commands.bytes());
        phy.put(SUPPORT_AP_UAPSD, &[]);
        let mut rates = Attributes::default();
        rates.put(BASIC_RATES, &[]);
        phy.put(BSS_PARAM | 0x8000, rates.bytes());
        let split = read(&phy);
        assert_eq!(split["basic_rates_writable"], true);
        assert_eq!(split["new_station"], true);
        assert_eq!(split["ap_uapsd"], true);
        assert_eq!(split["controller_uapsd"], false);
        assert_eq!(split["adaptive_setup"], true);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn pairing_station_requires_new_station_and_the_rate_on_the_selected_band() {
        use crate::session::wifi::pairing::Support;
        let mut phy = Attributes::default();
        let mut list = Attributes::default();
        let select = |phy: &Attributes, channel| {
            Support::select(
                Mode::Share,
                TxCapabilities {
                    basic_rates: [false, true],
                    ..tx_capabilities(phy.bytes())
                },
            )[pairing::band(channel)]
        };
        assert_eq!(select(&phy, 161), Support::MonitorRetry);
        list.number(1, u32::from(DEL_STATION));
        list.put(2, &[NEW_STATION]);
        phy.put(SUPPORTED_COMMANDS, list.bytes());
        assert_eq!(select(&phy, 161), Support::MonitorRetry);
        let mut split = Attributes::default();
        split.number(3, u32::from(NEW_STATION));
        phy.put(SUPPORTED_COMMANDS | 0x8000, split.bytes());
        assert_eq!(select(&phy, 6), Support::ApOnly);
        assert_eq!(select(&phy, 161), Support::Station);
        assert_eq!(
            Support::select(
                DEDICATED,
                TxCapabilities {
                    basic_rates: [true, false],
                    ..tx_capabilities(phy.bytes())
                }
            )[pairing::band(6)],
            Support::Station
        );
    }

    pub(in crate::session::wifi::interface) fn advertise(
        phy: Attributes,
        roles: &[u32],
        missing: Option<u16>,
    ) -> Attributes {
        advertise_tx(phy, roles, roles, missing)
    }

    fn advertise_tx(
        mut phy: Attributes,
        roles: &[u32],
        senders: &[u32],
        missing: Option<u16>,
    ) -> Attributes {
        let mut supported = Attributes::default();
        let mut tx = Attributes::default();
        let mut replies = Attributes::default();
        for frame in [0x10_u16, 0x30, 0x50, 0x70, 0xa0] {
            if Some(frame) != missing {
                replies.put(FRAME_TYPE, &frame.to_ne_bytes());
            }
        }
        for &role in roles {
            supported.put(role as u16, &[]);
            if matches!(role, AP | P2P_GO) && senders.contains(&role) {
                tx.put(role as u16, replies.bytes());
            }
        }
        phy.put(SUPPORTED, supported.bytes());
        phy.put(TX_FRAME_TYPES, tx.bytes());
        phy
    }

    // Model interface limits, not firmware TX or delivery. Give each
    // profile all required commands and frame subtypes to isolate admission.
    #[test]
    fn modern_driver_combinations_select_roles_before_interface_creation() {
        let mt_go = combination(&[(2, &[STATION, 8]), (1, &[P2P_GO]), (1, &[10])], 3, 2);
        let mt_ap = combination(&[(2, &[STATION, 8]), (1, &[AP]), (1, &[10])], 3, 1);
        let intel = |max_sta, roles, channels| {
            combination(
                &[(max_sta, &[STATION]), (1, roles), (1, &[10])],
                max_sta + 2,
                channels,
            )
        };
        let mvm_go = intel(1, &[8, P2P_GO], 2);
        let mvm_ap = intel(1, &[AP, 8, P2P_GO], 1);
        let mld_go = intel(2, &[8, P2P_GO], 2);
        let mld_ap = intel(2, &[AP, 8, P2P_GO], 1);
        let rtl_ap = combination(&[(1, &[STATION]), (1, &[AP, 8, P2P_GO])], 2, 1);
        let rtl_go = combination(&[(1, &[STATION]), (1, &[8, P2P_GO])], 2, 2);
        let ath12k = |contexts| {
            let mut combo = combination(
                &[(1, &[STATION]), (16, &[AP, 8, P2P_GO]), (1, &[10])],
                16,
                contexts,
            );
            combo.put(3, &[]);
            combo.number(7, 100);
            combo
        };
        let (ath_ap, ath_dual) = (ath12k(1), ath12k(2));
        for (name, limits, expected) in [
            ("mt792x", vec![&mt_go, &mt_ap], P2P_GO),
            ("iwlmvm", vec![&mvm_go, &mvm_ap], P2P_GO),
            ("iwlmld", vec![&mld_go, &mld_ap], P2P_GO),
            ("rtw89 single context", vec![&rtl_ap], AP),
            ("rtw89 dual context", vec![&rtl_ap, &rtl_go], P2P_GO),
            ("ath12k WCN7850", vec![&ath_ap, &ath_dual], AP),
        ] {
            let mut phy = advertise(radio(&limits, true), &[STATION, AP, P2P_GO, MONITOR], None);
            let mut commands = Attributes::default();
            for (i, cmd) in [
                NEW_INTERFACE,
                START_AP,
                SET_BSS,
                netlink::FRAME,
                NEW_STATION,
            ]
            .into_iter()
            .enumerate()
            {
                commands.number(i as u16, cmd.into());
            }
            phy.put(SUPPORTED_COMMANDS, commands.bytes());
            let view = profile(phy.bytes());
            let dedicated = ModeSupport::read(view, DEDICATED, SharedRole::Automatic);
            assert_eq!(dedicated.role, AP, "{name}");
            dedicated.check().unwrap();
            let shared = ModeSupport::read(view, Mode::Share, SharedRole::Automatic);
            shared.check().unwrap();
            assert_eq!(
                shared.shared_role(view, || Some(100)).unwrap(),
                expected,
                "{name}"
            );
            assert_eq!(
                shared.shared_role(view, || Some(102)).is_err(),
                name == "ath12k WCN7850",
                "{name}"
            );
            assert_eq!(view.concurrent(expected), expected == P2P_GO, "{name}");

            // The station is already connected on 149. Linux only allows
            // the card to initiate beacons on the 2.4 GHz channels.
            add_channel(&mut phy, 149, &[3]);
            add_channel(&mut phy, 1, &[]);
            add_channel(&mut phy, 6, &[]);
            let mut station = Attributes::default();
            station.number(FREQ, frequency(149));
            let view = Radio {
                data: phy.bytes(),
                station: station.bytes(),
                channels: &permitted_channels(phy.bytes()),
            };
            let start = shared.shared_start(view, RadioPolicy::CARD, frequency(149), || Some(100));
            assert_eq!(
                matches!(
                    start,
                    Ok(SharedStart::Separate {
                        station: 149,
                        xbox: 1
                    })
                ),
                expected == P2P_GO,
                "{name}"
            );
        }
        // ath11k QCA6390 / WCN6855 can lack monitor mode despite the
        // software monitor entry. Neither mode can receive controller data.
        let phy = advertise(radio(&[&rtl_ap], true), &[STATION, AP, P2P_GO], None);
        for mode in [DEDICATED, Mode::Share] {
            assert_eq!(
                ModeSupport::read(profile(phy.bytes()), mode, SharedRole::Automatic).unavailable(),
                Some("missing monitor mode")
            );
        }
    }

    #[test]
    fn audio_split_requires_two_go_contexts_monitor_and_legal_shared_fallback() {
        let eligible = |count, width, flags: &[u16], roles: &[u32], extra: Option<u16>| {
            let go = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, count);
            let mut phy = advertise(radio(&[&go], true), roles, None);
            add_channel(&mut phy, 149, flags);
            add_channel(&mut phy, 36, &[]);
            let mut station = Attributes::default();
            station.number(FREQ, frequency(149));
            station.number(WIDTH, width);
            if let Some(kind) = extra {
                if kind == MLO_LINKS {
                    station.put(kind, &[]);
                } else {
                    phy.put(kind, &[]);
                }
            }
            let view = Radio {
                data: phy.bytes(),
                station: station.bytes(),
                channels: &permitted_channels(phy.bytes()),
            };
            assert!(!view.audio_split_supported(153));
            assert!(!view.audio_split_supported(36));
            view.audio_split_supported(149)
        };
        let roles = &[STATION, P2P_GO, MONITOR];
        assert!(eligible(2, 3, &[], roles, None));
        assert!(!eligible(1, 3, &[], roles, None));
        assert!(!eligible(2, 3, &[], &[STATION, AP, MONITOR], None));
        assert!(!eligible(2, 3, &[], &[STATION, P2P_GO], None));
        for kind in [
            MLO_LINKS,
            combinations::WIPHY_RADIOS,
            combinations::WIPHY_INTERFACE_COMBINATIONS,
        ] {
            assert!(!eligible(2, 3, &[], roles, Some(kind)));
        }
        for flag in [2, 3, 5, 16] {
            assert!(!eligible(2, 3, &[flag], roles, None));
        }
        for width in [4, 5, 6, 13, 255] {
            assert!(!eligible(2, width, &[], roles, None));
        }
    }

    #[test]
    fn audio_split_rechecks_both_channels_and_never_borrows_ap_concurrency() {
        let ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 2);
        let mut station = Attributes::default();
        station.number(FREQ, frequency(44));
        station.number(WIDTH, 3);
        for contexts in [1, 2] {
            let go = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, contexts);
            for flag in [None, Some(2), Some(3), Some(5), Some(16)] {
                let mut phy = advertise(
                    radio(&[&go, &ap], true),
                    &[STATION, AP, P2P_GO, MONITOR],
                    None,
                );
                add_channel(&mut phy, 44, &[]);
                add_channel(&mut phy, 36, &[]);
                add_channel(&mut phy, 1, &[]);
                add_channel(&mut phy, 153, flag.as_slice());
                let view = Radio {
                    data: phy.bytes(),
                    station: station.bytes(),
                    channels: &permitted_channels(phy.bytes()),
                };
                assert!(!view.audio_split_channel(44, 36));
                assert!(!view.audio_split_channel(44, 44));
                assert!(!view.audio_split_channel(44, 1));
                assert!(!view.audio_split_channel(44, 149));
                assert_eq!(
                    view.audio_split_channel(44, 153),
                    contexts == 2 && flag.is_none()
                );
            }
        }
    }

    #[test]
    fn separate_start_respects_hardware_policy_and_never_beacons_on_no_ir() {
        use crate::session::wifi::hardware::tests::{FULL_TX, intel_43f0};
        let go = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 2);
        let intel = intel_43f0().card_policy(FULL_TX);
        let mt = mt7922_card().card_policy(FULL_TX);
        let start = |policy, flags: &[u16], width, channels: &[u8]| {
            let mut phy = advertise(radio(&[&go], true), &[STATION, P2P_GO, MONITOR], None);
            add_channel(&mut phy, 149, flags);
            for &channel in channels {
                add_channel(&mut phy, channel, &[]);
            }
            let mut station = Attributes::default();
            station.number(FREQ, frequency(149));
            station.number(WIDTH, width);
            let view = Radio {
                data: phy.bytes(),
                station: station.bytes(),
                channels: &permitted_channels(phy.bytes()),
            };
            ModeSupport::for_policy(view, Mode::Share, policy).shared_start(
                view,
                policy,
                frequency(149),
                || None,
            )
        };
        assert_eq!(
            start(intel, &[3], 1, &[6, 36]).unwrap(),
            SharedStart::Separate {
                station: 149,
                xbox: 36
            }
        );
        assert_eq!(
            start(intel, &[], 1, &[1]).unwrap(),
            SharedStart::Current(P2P_GO)
        );
        assert!(start(intel, &[3], 6, &[1]).is_err());
        assert!(start(intel, &[3], 1, &[]).is_err());
        for flags in [&[3, 2], &[3, 5], &[3, 16]] {
            assert!(!matches!(
                start(intel, flags, 1, &[1]),
                Ok(SharedStart::Separate { .. })
            ));
        }
        assert!(!matches!(
            start(mt, &[3], 1, &[1]),
            Ok(SharedStart::Separate { .. })
        ));
    }

    #[test]
    fn split_roles_and_tx_permissions_are_merged_only_within_the_same_role() {
        let mut phy = radio(&[], false);
        let mut software = Attributes::default();
        software.put(7, &[]);
        phy.put(SOFTWARE, software.bytes());
        software.put(MONITOR as u16, &[]);
        phy.put(SOFTWARE | 0x8000, software.bytes());
        for role in [STATION, AP, MONITOR] {
            let mut roles = Attributes::default();
            roles.put(role as u16, &[]);
            phy.put(SUPPORTED | 0x8000, roles.bytes());
        }
        let add = |phy: &mut Attributes, role: u32, frame: u16| {
            let mut replies = Attributes::default();
            replies.put(FRAME_TYPE, &frame.to_ne_bytes());
            let mut types = Attributes::default();
            types.put(role as u16, replies.bytes());
            phy.put(TX_FRAME_TYPES | 0x8000, types.bytes());
        };
        for frame in [0x10, 0x30, 0x50, 0xa0] {
            add(&mut phy, AP, frame);
        }
        add(&mut phy, P2P_GO, 0x70);
        assert_eq!(
            ModeSupport::read(profile(phy.bytes()), DEDICATED, SharedRole::Automatic).unavailable(),
            Some("missing Xbox pairing and encryption reply TX")
        );
        add(&mut phy, AP, 0x70);
        ModeSupport::read(profile(phy.bytes()), DEDICATED, SharedRole::Automatic)
            .check()
            .unwrap();
    }

    #[test]
    fn software_monitor_saves_a_slot_but_cannot_supply_a_missing_mode() {
        let roles = &[STATION, AP, MONITOR];
        let phy = advertise(radio(&[], true), roles, None);
        ModeSupport::read(profile(phy.bytes()), DEDICATED, SharedRole::Automatic)
            .check()
            .unwrap();
        assert!(
            ModeSupport::read(profile(phy.bytes()), Mode::Share, SharedRole::Automatic)
                .check()
                .is_err()
        );
        for (phy, channels) in [
            (phy, false),
            (advertise(radio(&[], true), &[STATION, AP], None), true),
            (advertise(radio(&[], true), &[STATION, MONITOR], None), true),
            (advertise(radio(&[], true), roles, Some(0x70)), true),
            (advertise(radio(&[], false), roles, None), true),
        ] {
            let mut radio = profile(phy.bytes());
            if !channels {
                radio.channels = &[];
            }
            let support = ModeSupport::read(radio, DEDICATED, SharedRole::Automatic);
            let error = support.check().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert_eq!(error.to_string(), WAKE.eligible(support).unwrap_err());
        }
    }

    #[test]
    fn frame_subtypes_require_matching_nl80211_commands() {
        let roles = &[STATION, AP, MONITOR];
        let required = [NEW_INTERFACE, START_AP, SET_BSS, netlink::FRAME];
        for missing in required.into_iter().map(Some).chain([None]) {
            let mut phy = advertise(radio(&[], true), roles, None);
            for (i, command) in required.into_iter().enumerate() {
                if Some(command) != missing {
                    let mut commands = Attributes::default();
                    commands.number(i as u16, command.into());
                    phy.put(SUPPORTED_COMMANDS, commands.bytes());
                }
            }
            assert_eq!(
                ModeSupport::read(profile(phy.bytes()), DEDICATED, SharedRole::Automatic)
                    .check()
                    .is_ok(),
                missing.is_none()
            );
        }
    }

    #[test]
    fn mt7922_sharing_never_falls_back_to_a_conventional_ap() {
        let combo = combination(&[(1, &[STATION]), (1, &[AP, P2P_GO])], 2, 1);
        let ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let roles = &[STATION, AP, P2P_GO, MONITOR];
        let phy = advertise(radio(&[&combo], true), roles, None);
        let sharing = mt7922_card()
            .card_policy(tx_capabilities(phy.bytes()))
            .shared_role;
        for mode in [Mode::Share, Mode::Independent] {
            let shared = ModeSupport::read(profile(phy.bytes()), mode, sharing);
            assert_eq!(shared.role, P2P_GO);
            shared.check().unwrap();
        }
        assert_eq!(
            ModeSupport::read(profile(phy.bytes()), Mode::Share, SharedRole::Automatic).role,
            AP
        );
        for phy in [
            advertise(radio(&[&combo], true), &[STATION, AP, MONITOR], None),
            advertise_tx(radio(&[&combo], true), roles, &[AP], None),
            advertise(radio(&[&ap], true), roles, None),
        ] {
            for mode in [Mode::Share, Mode::Independent] {
                assert!(
                    ModeSupport::read(profile(phy.bytes()), mode, sharing)
                        .check()
                        .is_err()
                );
            }
            ModeSupport::read(profile(phy.bytes()), DEDICATED, sharing)
                .check()
                .unwrap();
        }
    }

    #[test]
    fn shared_management_tx_can_require_a_group_owner_even_on_one_channel() {
        let combo = combination(&[(1, &[STATION]), (1, &[AP, P2P_GO])], 2, 1);
        let go_only = advertise_tx(
            radio(&[&combo], true),
            &[STATION, AP, P2P_GO, MONITOR],
            &[P2P_GO],
            None,
        );
        assert_eq!(
            ModeSupport::read(profile(go_only.bytes()), Mode::Share, SharedRole::Automatic).role,
            P2P_GO
        );
        ModeSupport::read(profile(go_only.bytes()), Mode::Share, SharedRole::Automatic)
            .check()
            .unwrap();
        for mode in [DEDICATED, Mode::Dedicated(Some(36))] {
            let go = ModeSupport::for_policy(profile(go_only.bytes()), mode, RadioPolicy::CARD);
            go.check().unwrap();
            assert_eq!(go.role, P2P_GO);
            assert!(
                ModeSupport::for_policy(profile(go_only.bytes()), mode, RadioPolicy::REFERENCE)
                    .check()
                    .is_err()
            );
        }
        let receiver = Mode::Receiver {
            ifindex: 4,
            resume: None,
        };
        assert!(
            ModeSupport::for_policy(profile(go_only.bytes()), receiver, RadioPolicy::CARD)
                .check()
                .is_err()
        );
    }

    #[test]
    fn dedicated_wake_needs_hardware_and_a_trigger_independent_of_driver_hints() {
        let combo = combination(&[(2, &[AP, MONITOR])], 2, 1);
        let phy = advertise(radio(&[&combo], false), &[STATION, AP, MONITOR], None);
        let ap = ModeSupport::read(profile(phy.bytes()), DEDICATED, SharedRole::Automatic);
        let mut wake = WAKE;
        assert_eq!(wake.eligible(ap), Ok(Magic));
        wake.hardware = None;
        assert!(wake.eligible(ap).is_err());
        wake.hardware = Some(true);
        wake.trigger = None;
        assert!(wake.eligible(ap).is_err());
        wake.trigger = Some(Disconnect);
        assert_eq!(wake.eligible(ap), Ok(Disconnect));
    }

    #[test]
    fn shared_wake_requires_a_real_ap_without_roaming_or_disconnect_wake() {
        let wake = Wake {
            shared: true,
            ..WAKE
        };
        for role in [P2P_GO, AP] {
            let combo = combination(&[(2, &[STATION, role])], 2, 1);
            let phy = advertise(radio(&[&combo], true), &[STATION, role, MONITOR], None);
            let support =
                ModeSupport::read(profile(phy.bytes()), Mode::Share, SharedRole::Automatic);
            support.check().unwrap();
            assert_eq!(support.role, role);
            assert_eq!(wake.eligible(support).is_ok(), role == AP);
            if role == AP {
                let roam = Wake {
                    roaming: true,
                    ..wake
                };
                let loss = Wake {
                    trigger: Some(Disconnect),
                    ..wake
                };
                assert!(roam.eligible(support).is_err());
                assert!(loss.eligible(support).is_err());
            }
        }
    }

    #[test]
    fn shared_role_can_resolve_a_known_beacon_interval_mismatch_only_with_a_valid_go() {
        let mut ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        ap.put(3, &[]);
        let go = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 1);
        let phy = advertise(
            radio(&[&ap, &go], true),
            &[STATION, AP, P2P_GO, MONITOR],
            None,
        );
        let sharing = mt7922_card()
            .card_policy(tx_capabilities(phy.bytes()))
            .shared_role;
        let select = |data: &Attributes, role, tu, station: &[u8]| {
            let mode = ModeSupport::read(profile(data.bytes()), Mode::Share, role);
            mode.check()?;
            mode.shared_role(
                Radio {
                    station,
                    ..profile(data.bytes())
                },
                || tu,
            )
        };
        assert_eq!(
            select(&phy, SharedRole::Automatic, Some(100), &[]).unwrap(),
            AP
        );
        assert_eq!(select(&phy, SharedRole::Automatic, None, &[]).unwrap(), AP);
        assert_eq!(
            select(&phy, SharedRole::Automatic, Some(200), &[]).unwrap(),
            P2P_GO
        );
        let choices = ModeSupport::roam_channels(profile(phy.bytes()), SharedRole::Automatic);
        assert_eq!(choices[0].role, AP);
        assert_eq!(choices[0].independent, Some(P2P_GO));
        assert_eq!(
            ModeSupport::roam_channels(profile(phy.bytes()), sharing)[0].role,
            P2P_GO
        );
        for tu in [None, Some(100), Some(200)] {
            assert_eq!(select(&phy, sharing, tu, &[]).unwrap(), P2P_GO);
        }
        let no_tx = advertise_tx(
            radio(&[&ap, &go], true),
            &[STATION, AP, P2P_GO, MONITOR],
            &[AP],
            None,
        );
        assert!(select(&no_tx, SharedRole::Automatic, Some(200), &[]).is_err());
        assert_eq!(
            ModeSupport::roam_channels(profile(no_tx.bytes()), SharedRole::Automatic)[0]
                .independent,
            None
        );
        assert!(ModeSupport::roam_channels(profile(no_tx.bytes()), sharing).is_empty());
        let mut narrow = Attributes::default();
        narrow.number(WIDTH, 6);
        assert!(select(&phy, SharedRole::Automatic, Some(200), narrow.bytes()).is_err());
        let mut both = combination(&[(1, &[STATION]), (1, &[AP, P2P_GO])], 2, 1);
        both.put(3, &[]);
        let matched = advertise(radio(&[&both], true), &[STATION, AP, P2P_GO, MONITOR], None);
        assert!(select(&matched, SharedRole::Automatic, Some(200), &[]).is_err());
        let ap_unrestricted = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let no_reverse = advertise(
            radio(&[&both, &ap_unrestricted], true),
            &[STATION, AP, P2P_GO, MONITOR],
            None,
        );
        assert!(select(&no_reverse, sharing, Some(200), &[]).is_err());
    }
}
