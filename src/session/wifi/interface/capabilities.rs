//! Separate advertised radio capabilities from connection readiness and
//! from what a particular firmware actually does while the host sleeps.
use super::*;
use crate::power;

const SUPPORTED_COMMANDS: u16 = 50;

// Merge command attributes from all parts of a split wiphy dump.
fn supports_command(data: &[u8], command: u8) -> bool {
    attributes(data)
        .filter(|(kind, _)| *kind == SUPPORTED_COMMANDS)
        .flat_map(|(_, list)| attributes(list))
        .any(|(_, entry)| entry == u32::from(command).to_ne_bytes())
}

// nl80211 advertises NEW_STATION for the driver's station operations.
// DEL_STATION is not a separate entry in the supported command dump.
pub(super) fn station_tx(data: &[u8]) -> bool {
    supports_command(data, NEW_STATION)
}

// Wiphy dumps can split a band's rates and frequencies across messages.
// NL80211_BAND_ATTR_RATES / NL80211_BITRATE_ATTR_RATE uses 100 kb/s units.
// There is no capability bit guaranteeing monitor TX for this subtype.
pub(super) fn basic_rates(data: &[u8]) -> [bool; 2] {
    let mut rates = [false; 2]; // NL80211_BAND_2GHZ, NL80211_BAND_5GHZ
    for (band, info) in attributes(data)
        .filter(|(kind, _)| *kind == BANDS)
        .flat_map(|(_, bands)| attributes(bands))
    {
        if let Some(available) = rates.get_mut(usize::from(band))
            && let Some(list) = get(info, 2)
        {
            *available |= attributes(list).any(|(_, entry)| number(entry, 1) == Some(60));
        }
    }
    rates
}

#[derive(Clone, Copy)]
pub(super) struct ModeSupport {
    pub(super) role: u32,
    advertised: bool,
    monitor: bool,
    replies: bool,
    pub(super) combination: Sharing,
    commands: bool,
    channels: bool,
}

impl ModeSupport {
    pub(super) fn read(data: &[u8], mode: Mode, channels: bool, require_go: bool) -> Self {
        // Conventional AP + station can freeze MT7922 reception, even
        // without controllers. Validate the GO role or refuse sharing.
        let role = if mode.is_shared() && require_go {
            P2P_GO
        } else {
            ap_role(mode, data)
        };
        Self::for_role(data, mode, channels, role)
    }

    pub(super) fn for_role(data: &[u8], mode: Mode, channels: bool, role: u32) -> Self {
        let supported = get(data, SUPPORTED).unwrap_or_default();
        let combination = if mode.is_shared() {
            sharing_support(data, role, 1)
        } else {
            combination_support(data, [role as u16, MONITOR as u16], 1)
        };
        // The per-role list describes frame subtypes. The command list
        // separately describes which operations actually exist.
        let commands = get(data, SUPPORTED_COMMANDS).is_none()
            || [NEW_INTERFACE, START_AP, SET_BSS, netlink::FRAME]
                .into_iter()
                .all(|cmd| supports_command(data, cmd));
        Self {
            role,
            commands,
            advertised: get(supported, role as u16).is_some(),
            // SOFTWARE only discounts slots. Drivers can disable monitor
            // mode while still listing it in SOFTWARE.
            monitor: get(supported, MONITOR as u16).is_some(),
            replies: supports_replies(data, role),
            combination,
            channels,
        }
    }

    // Only switch an AP with a known beacon mismatch. A mandatory GO
    // (including MT7922 sharing) never falls back to a conventional AP.
    pub(super) fn shared_role(
        self,
        phy: &[u8],
        station: &[u8],
        interval: impl FnOnce() -> Option<u16>,
    ) -> io::Result<u32> {
        let tu = (self.combination == Sharing::MatchBeacon)
            .then(interval)
            .flatten();
        if self.role == AP && tu.is_some_and(|v| v != XBOX_BEACON_TU) {
            let go = Self::for_role(phy, Mode::Share, self.channels, P2P_GO);
            if go.check().is_ok() && go.combination == Sharing::Supported {
                go.combination.check(station, || None)?;
                return Ok(P2P_GO);
            }
        }
        self.combination.check(station, || tu)?;
        Ok(self.role)
    }

    fn unavailable(self) -> Option<&'static str> {
        if self.role == P2P_GO && !self.advertised {
            Some("missing Wi-Fi Direct group owner required for safe sharing")
        } else if !self.advertised {
            Some("missing access point mode")
        } else if !self.monitor {
            Some("missing monitor mode")
        } else if !self.commands {
            Some("driver lacks interface creation, AP startup, BSS setup or frame TX")
        } else if !self.replies {
            Some("missing Xbox management frame TX permissions")
        } else if self.combination == Sharing::Unsupported {
            Some("unsupported interface combination")
        } else if !self.channels {
            Some("no permitted Xbox channels")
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

// These upstream AP paths request WOW_ASSOC_REQ_EVENT. There is no
// nl80211 capability bit for it. Never gate an attempt on this hint.
fn association(driver: &str) -> &'static str {
    let (family, bus) = driver.split_once('_').unwrap_or((driver, ""));
    if matches!(family, "ath10k" | "ath11k" | "ath12k")
        && matches!(bus, "" | "pci" | "ahb" | "sdio" | "usb" | "snoc")
    {
        "Expected (driver requests AP association events)"
    } else if driver == "mt7921e" {
        "Experimental (no known AP association wake trigger)"
    } else {
        "Experimental (driver behavior unknown)"
    }
}

impl Survey {
    pub(super) fn support(&self, mode: Mode) -> ModeSupport {
        ModeSupport::read(&self.hardware, mode, !self.channels.is_empty(), self.mt7922)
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

    pub(super) fn report(&self, driver: &str, mode: Mode) {
        let data = &self.hardware;
        let mut channels = self.channels.clone();
        channels.sort_unstable();
        let dedicated = self.support(Mode::Dedicated(None));
        let shared = self.support(Mode::Share);
        if self.mt7922 {
            println!(
                "  MT7922           Shared mode requires P2P-GO to avoid conventional AP reception stalls"
            );
        }
        let selected = if mode.is_shared() { shared } else { dedicated };
        println!(
            "  AP {} · monitor {} · AP management TX {} · Xbox channels {channels:?}",
            dedicated.advertised, dedicated.monitor, dedicated.replies
        );
        println!("  Dedicated mode    {}", dedicated.describe());
        println!("  Shared mode       {}", shared.describe());
        if selected.unavailable().is_none() {
            let policy = match mode {
                Mode::Share if self.current.is_some() => {
                    "Fixed to the Wi-Fi connection · passive optimization"
                }
                Mode::Share | Mode::Independent => {
                    "Independent while disconnected · Wi-Fi auto-connect stays enabled"
                }
                Mode::Dedicated(Some(_)) => "Fixed by --channel",
                _ if channels.len() == 1 => "One permitted Xbox channel",
                _ => "Automatic scanning and optimization",
            };
            println!("  Channel policy    {policy}");
            let [low, high] = basic_rates(data);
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
            let station = if eligible.contains(&true) && station_tx(data) {
                "temporary station eligible at 6 Mb/s"
            } else {
                "no temporary station"
            };
            println!("  Pairing           {retry} · {station} · needs a live test");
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
            Ok(_) => println!("  Association wake  {}", association(driver)),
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
mod tests {
    use super::super::tests::{combination, radio};
    use super::*;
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
        assert_eq!(basic_rates(phy.bytes()), [false, false]);
        band(&mut phy, 0, 10);
        band(&mut phy, 3, 60); // 6 GHz is not an Xbox channel
        assert_eq!(basic_rates(phy.bytes()), [false, false]);
        band(&mut phy, 1, 60);
        band(&mut phy, 1, 120);
        let rates = basic_rates(phy.bytes());
        assert_eq!(
            Support::select(DEDICATED, rates, false)[pairing::band(6)],
            Support::ApOnly
        );
        assert_eq!(
            Support::select(Mode::Share, rates, false)[pairing::band(161)],
            Support::MonitorRetry
        );
        band(&mut phy, 0, 60);
        let rates = basic_rates(phy.bytes());
        assert_eq!(
            Support::select(DEDICATED, rates, false)[pairing::band(6)],
            Support::MonitorRetry
        );
        let receiver = Mode::Receiver {
            ifindex: 2,
            resume: None,
        };
        assert_eq!(
            Support::select(receiver, rates, true)[pairing::band(36)],
            Support::Receiver
        );
    }

    #[test]
    fn pairing_station_requires_new_station_and_the_rate_on_the_selected_band() {
        use crate::session::wifi::pairing::Support;
        let mut phy = Attributes::default();
        let mut list = Attributes::default();
        let select = |phy: &Attributes, channel| {
            Support::select(Mode::Share, [false, true], station_tx(phy.bytes()))
                [pairing::band(channel)]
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
            Support::select(DEDICATED, [true, false], true)[pairing::band(6)],
            Support::Station
        );
    }

    fn advertise(phy: Attributes, roles: &[u32], missing: Option<u16>) -> Attributes {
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

    #[test]
    fn software_monitor_saves_a_slot_but_cannot_supply_a_missing_mode() {
        let roles = &[STATION, AP, MONITOR];
        let phy = advertise(radio(&[], true), roles, None);
        ModeSupport::read(phy.bytes(), DEDICATED, true, false)
            .check()
            .unwrap();
        assert!(
            ModeSupport::read(phy.bytes(), Mode::Share, true, false)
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
            let support = ModeSupport::read(phy.bytes(), DEDICATED, channels, false);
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
                ModeSupport::read(phy.bytes(), DEDICATED, true, false)
                    .check()
                    .is_ok(),
                missing.is_none()
            );
        }
    }

    #[test]
    fn optional_tx_status_preserves_the_mt7922_and_receiver_paths() {
        for mode in [
            Mode::Share,
            Mode::Independent,
            DEDICATED,
            Mode::Dedicated(Some(36)),
        ] {
            assert!(!mode.tx_feedback(true));
            assert!(mode.tx_feedback(false));
        }
        let receiver = Mode::Receiver {
            ifindex: 42,
            resume: None,
        };
        assert!(!receiver.tx_feedback(false));
    }

    #[test]
    fn mt7922_sharing_never_falls_back_to_a_conventional_ap() {
        let combo = combination(&[(1, &[STATION]), (1, &[AP, P2P_GO])], 2, 1);
        let ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let roles = &[STATION, AP, P2P_GO, MONITOR];
        let phy = advertise(radio(&[&combo], true), roles, None);
        for mode in [Mode::Share, Mode::Independent] {
            let shared = ModeSupport::read(phy.bytes(), mode, true, true);
            assert_eq!(shared.role, P2P_GO);
            shared.check().unwrap();
        }
        assert_eq!(
            ModeSupport::read(phy.bytes(), Mode::Share, true, false).role,
            AP
        );
        for phy in [
            advertise(radio(&[&combo], true), &[STATION, AP, MONITOR], None),
            advertise_tx(radio(&[&combo], true), roles, &[AP], None),
            advertise(radio(&[&ap], true), roles, None),
        ] {
            for mode in [Mode::Share, Mode::Independent] {
                assert!(
                    ModeSupport::read(phy.bytes(), mode, true, true)
                        .check()
                        .is_err()
                );
            }
            ModeSupport::read(phy.bytes(), DEDICATED, true, true)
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
        assert_eq!(ap_role(Mode::Share, go_only.bytes()), P2P_GO);
        ModeSupport::read(go_only.bytes(), Mode::Share, true, false)
            .check()
            .unwrap();
        assert!(
            ModeSupport::read(go_only.bytes(), DEDICATED, true, false)
                .check()
                .is_err()
        );
    }

    #[test]
    fn dedicated_wake_needs_hardware_and_a_trigger_independent_of_driver_hints() {
        let combo = combination(&[(2, &[AP, MONITOR])], 2, 1);
        let phy = advertise(radio(&[&combo], false), &[STATION, AP, MONITOR], None);
        let ap = ModeSupport::read(phy.bytes(), DEDICATED, true, false);
        let mut wake = WAKE;
        assert_eq!(wake.eligible(ap), Ok(Magic));
        wake.hardware = None;
        assert!(wake.eligible(ap).is_err());
        wake.hardware = Some(true);
        wake.trigger = None;
        assert!(wake.eligible(ap).is_err());
        wake.trigger = Some(Disconnect);
        assert_eq!(wake.eligible(ap), Ok(Disconnect));
        for driver in ["ath10k_pci", "ath11k_ahb", "ath12k", "ath12k_pci"] {
            assert!(association(driver).starts_with("Expected"));
        }
        for driver in ["mt7921e", "new_wifi", "ath12k_other", "ath12k2"] {
            assert!(association(driver).starts_with("Experimental"));
        }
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
            let support = ModeSupport::read(phy.bytes(), Mode::Share, true, false);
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
        let select = |data: &Attributes, mt, tu, station: &[u8]| {
            let mode = ModeSupport::read(data.bytes(), Mode::Share, true, mt);
            mode.check()?;
            mode.shared_role(data.bytes(), station, || tu)
        };
        assert_eq!(select(&phy, false, Some(100), &[]).unwrap(), AP);
        assert_eq!(select(&phy, false, None, &[]).unwrap(), AP);
        assert_eq!(select(&phy, false, Some(200), &[]).unwrap(), P2P_GO);
        for tu in [None, Some(100), Some(200)] {
            assert_eq!(select(&phy, true, tu, &[]).unwrap(), P2P_GO);
        }
        let no_tx = advertise_tx(
            radio(&[&ap, &go], true),
            &[STATION, AP, P2P_GO, MONITOR],
            &[AP],
            None,
        );
        assert!(select(&no_tx, false, Some(200), &[]).is_err());
        let mut narrow = Attributes::default();
        narrow.number(WIDTH, 6);
        assert!(select(&phy, false, Some(200), narrow.bytes()).is_err());
        let mut both = combination(&[(1, &[STATION]), (1, &[AP, P2P_GO])], 2, 1);
        both.put(3, &[]);
        let matched = advertise(radio(&[&both], true), &[STATION, AP, P2P_GO, MONITOR], None);
        assert!(select(&matched, false, Some(200), &[]).is_err());
        let ap_unrestricted = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
        let no_reverse = advertise(
            radio(&[&both, &ap_unrestricted], true),
            &[STATION, AP, P2P_GO, MONITOR],
            None,
        );
        assert!(select(&no_reverse, true, Some(200), &[]).is_err());
    }
}
