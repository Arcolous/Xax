// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Select legal channels and an AP role, then create the socket-owned
//! interfaces only after rechecking the station and any required roam.
use super::*;
use crate::session::wifi::{ReceptionStalled, feedback, hardware::ReceptionCheck, station_changed};
use capabilities::{ModeSupport, SharedStart};

// The live planner and offline fixtures resolve the same per-radio defaults.
// Per-controller observations and explicit diagnostic trials are applied later.
#[derive(Clone, Copy)]
pub(in crate::session::wifi) struct Setup {
    pub policy: RadioPolicy,
    pub pairing: [pairing::Support; 2],
    pub adapt: super::super::adaptive::Permissions,
}

impl Setup {
    pub(super) fn resolve(mode: Mode, policy: RadioPolicy, tx: TxCapabilities) -> Self {
        Self {
            policy,
            pairing: pairing::Support::select(mode, tx),
            adapt: policy.adapt.for_mode(mode),
        }
    }
}

pub(in crate::session::wifi) struct Plan {
    pub(super) nl: Nl80211,
    pub(super) name: String,
    pub history: Option<passive::History>,
    pub phy: u32,
    pub setup: Setup,
    pub(in crate::session::wifi) parent: u32,
    pub(super) roam: Option<roam::Target>,
    pub preference: roam::Preference,
    preferred: Vec<roam::Channel>,
    independent: Option<IndependentRole>,
    pub mac: Mac,
    pub scan: Vec<u8>,
    pub mode: Mode,
    pub wake: Option<wow::Trigger>,
    pub(super) ap_role: u32,
    pub(super) separate_station: Option<u8>,
    pub allow_audio_split: bool,
    handoff: nm::Handoff,
    pub tx: TxCapabilities,
}

// A multi-radio card can advertise disjoint AP and GO channels. Choose
// the role once, before creating interfaces, using the normal saved-channel
// order. Never feed a channel from another role to a live AP.
pub(super) struct IndependentRole {
    role: u32,
    channels: Vec<u8>,
    handoff: nm::Handoff,
}

impl IndependentRole {
    pub(super) fn other(
        radio: Radio<'_>,
        policy: RadioPolicy,
        primary: u32,
        scan: &[u8],
    ) -> Option<Self> {
        if !radio.multi() || !policy.adapt.role || policy.shared_role != SharedRole::Automatic {
            return None;
        }
        let role = if primary == AP { P2P_GO } else { AP };
        ModeSupport::for_role(radio, Mode::Independent, role)
            .check()
            .ok()?;
        let channels = radio.available(Mode::Independent, role);
        channels.iter().any(|ch| !scan.contains(ch)).then(|| Self {
            role,
            channels,
            handoff: radio.handoff(role, policy.shared_role),
        })
    }

    pub(super) fn choose(
        self,
        primary: &mut Vec<u8>,
        hint: Option<u8>,
    ) -> Option<(u32, nm::Handoff)> {
        // Select the role before preferring 5 GHz. Otherwise a different
        // role's 5 GHz channel can displace the only proven reconnect path.
        if hint.is_some_and(|ch| !primary.contains(&ch) && self.channels.contains(&ch)) {
            *primary = self.channels;
            Some((self.role, self.handoff))
        } else {
            None
        }
    }

    // Reinspection starts with the default role even when the saved
    // channel selected the other one. Validate the failed role, then
    // give the single startup retry only the alternate role's channels.
    pub(super) fn after_refusal(
        self,
        primary: &mut Vec<u8>,
        failed_go: bool,
        channel: u8,
    ) -> io::Result<Option<(u32, nm::Handoff)>> {
        let other_failed = (self.role == P2P_GO) == failed_go;
        let failed = if other_failed {
            &self.channels
        } else {
            &*primary
        };
        if !failed.contains(&channel) {
            return Err(station_changed());
        }
        if other_failed {
            return Ok(None);
        }
        *primary = self.channels;
        Ok(Some((self.role, self.handoff)))
    }
}

// Only retry a definite rejection while creating a private interface or
// starting its beacon. Preserve station changes and ambiguous I/O failures.
#[derive(Debug)]
pub(in crate::session::wifi) struct Refused {
    message: String,
    channel: Option<u8>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

pub(super) fn setup_error(context: &str, channel: Option<u8>, e: io::Error) -> io::Error {
    use nix::libc::{EBUSY, EINVAL, ENOSPC, EOPNOTSUPP};
    let message = format!("{context}: {e}");
    if matches!(e.raw_os_error(), Some(EBUSY | EINVAL | ENOSPC | EOPNOTSUPP)) {
        io::Error::other(Refused { message, channel })
    } else {
        io::Error::other(message)
    }
}

pub(in crate::session::wifi) fn rejection(e: &io::Error) -> Option<&Refused> {
    e.get_ref()?.downcast_ref()
}

// An interface refusal precedes beacon setup. Give the usual alternate
// role the original first choice, even if the trial channel is AP-only.
// Only a rejected beacon or basic rate warrants retrying the same role.
fn retry_target(error: &io::Error, planned: u8, original: Option<u8>) -> (u8, Option<u8>) {
    if rejection(error).and_then(|r| r.channel) == Some(planned) {
        (planned, original)
    } else {
        (original.unwrap_or(planned), None)
    }
}

// A rejected beacon can be specific to the primary frequency. Never
// retune a shared or user-pinned channel.
fn alternate_channel(mode: Mode, scan: &[u8], error: &io::Error) -> Option<u8> {
    let failed = rejection(error)?.channel?;
    if mode != Mode::Dedicated(None) {
        return None;
    }
    scan.iter()
        .copied()
        .filter(|&ch| ch != failed)
        .min_by_key(|&ch| pairing::band(ch) == pairing::band(failed))
}

impl Survey {
    pub(super) fn plan(self, name: &str, mode: Mode, probe: bool) -> io::Result<Plan> {
        let path = Path::new("/sys/class/net").join(name);
        let support = self.support(mode);
        let radio = self.radio();
        let (nl, phy, parent) = (&self.nl, self.phy, self.parent);
        let (station, current) = (radio.station, self.current);
        let mut ap_role = support.role;
        // Stable per physical radio even if the desktop randomizes the station address.
        let permanent = fs::read_to_string(path.join("phy80211/macaddress"))?;
        let mac = if matches!(mode, Mode::Receiver { .. }) {
            receiver_address(permanent.trim())?
        } else {
            super::card_address(permanent.trim())
        };
        check_address(mode, station, mac, &path)?;
        if let ReceptionCheck::BeforeSharing(model) = self.policy.reception
            && mode == Mode::Share
            && !probe
            && let Some(mhz) = current
            && health::stalled_before_start(nl, parent, mhz)
        {
            eprintln!(
                "{model} is already transmitting without reception. Leaving Wi-Fi unchanged."
            );
            return Err(io::Error::other(ReceptionStalled));
        }
        // GET_INTERFACE already supplied the station's binary SSID. Without
        // it we can still measure this session, but cannot reuse observations.
        let history = get(station, SSID)
            .filter(|_| mode == Mode::Share && !probe)
            .and_then(|ssid| passive::History::open(mac, ssid));
        let mut separate = None;
        let roam = if mode == Mode::Share {
            let mhz = current.ok_or_else(station_changed)?;
            match support
                .shared_start(radio, self.policy, mhz, || {
                    health::station_interval(nl, parent)
                })
                .map_err(|e| self.channel_refusal(e))?
            {
                SharedStart::Current(role) => {
                    ap_role = role;
                    if role != support.role {
                        println!("The Wi-Fi beacon interval rules out AP mode. Using P2P-GO.");
                    }
                    None
                }
                SharedStart::Separate { station, xbox } => {
                    ap_role = P2P_GO;
                    separate = Some((station, xbox));
                    session_info!(
                        "Keeping Wi-Fi on channel {station}. Using channel {xbox} for Xbox Wireless."
                    );
                    None
                }
                SharedStart::Roam(choices) => {
                    let search = if probe {
                        roam::Search::Probe
                    } else {
                        roam::Search::Startup(history.as_ref())
                    };
                    let target =
                        roam::Target::find(name, mhz, &choices, search, || recent_aps(parent))
                            .map_err(|e| self.channel_refusal(e))?;
                    ap_role = target.role;
                    if probe {
                        println!(
                            "Sharing would roam from {mhz} MHz to 5 GHz on this network. Wi-Fi is unchanged."
                        );
                    }
                    Some(target)
                }
            }
        } else {
            None
        };
        let preferred = if mode == Mode::Share
            && roam.is_none()
            && matches!(current, Some(2400..=2500))
            && !probe
        {
            capabilities::ModeSupport::roam_channels(radio, self.policy.shared_role)
        } else {
            Vec::new()
        };
        if ap_role == P2P_GO {
            session_info!("Using a Wi-Fi Direct group owner.");
        }
        let scan = match (&roam, separate) {
            (Some(target), _) => vec![target.channel],
            (_, Some((_, xbox))) => vec![xbox],
            (None, None) => {
                let channels = radio.available(mode, ap_role);
                let channel = check_channel(mode, current, &channels).map_err(|e| {
                    if mode == Mode::Share {
                        self.channel_refusal(e)
                    } else {
                        e
                    }
                })?;
                mode.scan_order(channels, channel)
            }
        };
        let handoff = if mode.is_shared() {
            radio.handoff(ap_role, self.policy.shared_role)
        } else {
            nm::Handoff::Release
        };
        let independent = if mode == Mode::Independent {
            IndependentRole::other(radio, self.policy, ap_role, &scan)
        } else {
            None
        };
        // A split session's delivery and timing depend on both channels.
        // The shared cache is keyed by a single channel.
        let mut policy = self.policy;
        if separate.is_some() {
            policy.adapt.learn = false;
        }
        Ok(Plan {
            nl: self.nl,
            name: name.to_owned(),
            history,
            phy,
            setup: Setup::resolve(mode, policy, self.tx),
            parent,
            roam,
            preference: roam::Preference::default(),
            preferred,
            independent,
            mac,
            scan,
            mode,
            wake: None,
            ap_role,
            separate_station: separate.map(|(station, _)| station),
            allow_audio_split: false,
            handoff,
            tx: self.tx,
        })
    }
}

impl Plan {
    pub(super) fn can_split(&self, radio: Radio<'_>, wifi: u8) -> bool {
        number(radio.station, WIPHY) == Some(self.phy)
            && number(radio.station, IFTYPE) == Some(STATION)
            && self
                .history
                .as_ref()
                .is_none_or(|h| Some(h.ssid()) == get(radio.station, SSID))
            && radio.audio_split_supported(wifi)
    }

    // Only after normal sharing has settled on a permitted primary.
    // A pending roam or NO_IR split has its own startup and handoff rules.
    pub fn try_audio_split(
        &mut self,
        choose: impl FnOnce(&Self, &[u8], bool) -> Option<u8>,
    ) -> bool {
        let [wifi] = self.scan[..] else { return false };
        if !self.allow_audio_split || !self.direct_share(wifi) || self.wake.is_some() {
            return false;
        }
        let (Ok(station), Ok(data)) = (query(&self.nl, self.parent), hardware(&self.nl, self.phy))
        else {
            return false;
        };
        let radio = Radio {
            data: &data,
            station: &station,
            channels: &permitted_channels(&data),
        };
        if !self.can_split(radio, wifi) {
            return false;
        }
        let scan = discovery::supported(&data);
        let Some(channel) =
            choose(self, radio.channels, scan).filter(|&ch| radio.audio_split_channel(wifi, ch))
        else {
            return false;
        };
        // A scan or a concurrent roam can replace the network even on
        // the same primary. Do not apply its predecessor's history.
        if !query(&self.nl, self.parent).is_ok_and(|current| {
            get(&current, SSID) == get(&station, SSID)
                && number(&current, FREQ) == Some(frequency(wifi))
                && number(&current, WIPHY) == Some(self.phy)
        }) {
            return false;
        }
        println!("Trying Xbox Wireless on channel {channel} while Wi-Fi stays on channel {wifi}.");
        self.separate_station = Some(wifi);
        self.scan[0] = channel;
        self.handoff = nm::Handoff::AudioTrial;
        self.ap_role = P2P_GO;
        self.setup.policy.split_stereo = true;
        self.setup.policy.adapt.learn = false;
        self.setup.adapt.learn = false;
        self.setup.adapt.role = false;
        true
    }

    pub fn direct_share(&self, station: u8) -> bool {
        self.mode == Mode::Share
            && self.roam.is_none()
            && self.separate_station.is_none()
            && self.scan == [station]
    }

    pub fn inspect(name: &str, mode: Mode, cache_only: bool) -> io::Result<Self> {
        Survey::read(name, mode, false)?.plan(name, mode, cache_only)
    }

    // Resolve eligibility before asking the network manager for any scans.
    // Automatic switching keeps normal play on an ineligible card.
    pub fn with_wake(name: &str, mode: Mode, automatic: bool) -> io::Result<Self> {
        let survey = Survey::read(name, mode, false)?;
        let wake = match survey.request_wake(mode) {
            Ok(trigger) => Some(trigger),
            Err(e) if automatic => {
                eprintln!("Wi-Fi wake unavailable on {name}: {e}. Using normal suspend.");
                None
            }
            Err(e) => return Err(e),
        };
        let mut plan = survey.plan(name, mode, false)?;
        if wake.is_some() && plan.ap_role != AP {
            return Err(station_changed());
        }
        plan.wake = wake;
        Ok(plan)
    }

    pub(in crate::session::wifi) fn prepare_channels(
        &mut self,
        start: super::super::Start,
        bonds: &super::super::Bonds,
        native: Mac,
    ) -> (Option<saved::Channel>, Option<ReconnectChannel>) {
        use super::super::Start;
        let Some(other) = self.independent.take().filter(|_| {
            self.wake.is_none()
                && !matches!(start, Start::TestWake | Start::Triggers)
                && !bonds.paired().is_empty()
        }) else {
            return saved::Channel::prepare(
                self.mode,
                start,
                &mut self.scan,
                bonds,
                native,
                self.mac,
            );
        };
        let saved = saved::Channel::load(bonds, native);
        let hint = saved.hint(bonds, native, self.mac, |ch| {
            self.scan.contains(&ch) || other.channels.contains(&ch)
        });
        if let Some((role, handoff)) = other.choose(&mut self.scan, hint) {
            self.ap_role = role;
            self.handoff = handoff;
        }
        let first = self.mode.prefer_saved(&mut self.scan, hint);
        ((!start.read_only()).then_some(saved), Some(first))
    }

    // Reserve the saved Xbox identity and validate its bonds before touching
    // Wi-Fi. The caller keeps the shared connection guard until both interfaces are gone.
    pub fn prepare_share(&mut self, name: &str) -> io::Result<Option<roam::SharedConnection>> {
        if self.mode.is_shared() {
            // A dongle handoff may have left a pending station cleanup.
            roam::restore_service(name)?;
        }
        if self.mode != Mode::Share {
            return Ok(None);
        }
        let required = self.roam.is_some();
        let guard = roam::SharedConnection::start(
            name,
            self.parent,
            self.phy,
            self.roam.take(),
            &self.preference,
        )?;
        if !required {
            if self.wake.is_some() || self.preferred.is_empty() {
                return Ok(guard);
            }
            let Some((channel, role)) = guard.as_ref().and_then(|connection| {
                connection.prefer_five(
                    frequency(self.scan[0]),
                    &self.preferred,
                    roam::Search::Startup(self.history.as_ref()),
                    || recent_aps(self.parent),
                )
            }) else {
                // start() still checks the actual station before creating
                // either Xbox interface, even after an unsuccessful roam.
                return Ok(guard);
            };
            self.scan[0] = channel;
            self.ap_role = role;
        }
        let channel = self.scan[0];
        let station = query(&self.nl, self.parent)?;
        check_station(&station, Some(frequency(channel)))?;
        let phy = hardware(&self.nl, self.phy)?;
        if !allowed(&phy, channel) {
            return Err(io::Error::other(
                "Wi-Fi channel is no longer permitted for Xbox Wireless",
            ));
        }
        // Recheck the chosen role against current capabilities and the
        // destination BSS before creating either temporary interface.
        let channels = permitted_channels(&phy);
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &channels,
        };
        let support = capabilities::ModeSupport::for_role(radio, self.mode, self.ap_role);
        support.check()?;
        if !radio.available(self.mode, self.ap_role).contains(&channel) {
            return Err(station_changed());
        }
        let role =
            support.shared_role(radio, || health::station_interval(&self.nl, self.parent))?;
        if role != self.ap_role {
            println!("The new Wi-Fi beacon interval rules out AP mode. Using P2P-GO.");
            self.ap_role = role;
        }
        self.handoff = radio.handoff(role, self.setup.policy.shared_role);
        Ok(guard)
    }

    pub fn use_saved(&mut self, mac: Mac) -> io::Result<()> {
        if station_uses(&query(&self.nl, self.parent)?, mac)? {
            return Err(io::Error::other("Wi-Fi address conflict"));
        }
        self.mac = mac;
        Ok(())
    }

    pub(super) fn create(&self, role: u32, name: &str, mac: Option<&Mac>) -> io::Result<u32> {
        self.owner().create_with_monitor_flags(role, name, mac, &[])
    }

    fn owner(&self) -> Owner<'_> {
        Owner {
            nl: &self.nl,
            parent: self.parent,
            phy: self.phy,
            mode: self.mode,
        }
    }

    #[cfg(test)]
    pub(in crate::session::wifi) fn observer_address(&self, idx: u32) -> io::Result<Mac> {
        let info = query(&self.nl, idx)?;
        if number(&info, WIPHY) != Some(self.phy) || number(&info, IFTYPE) != Some(MONITOR) {
            return Err(invalid());
        }
        let mac: Mac = get(&info, MAC)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        if mac == [0; 6] || mac[0] & 1 != 0 {
            return Err(invalid());
        }
        Ok(mac)
    }

    pub(in crate::session::wifi) fn is_go(&self) -> bool {
        self.ap_role == P2P_GO
    }

    pub(in crate::session::wifi) fn alternate_role(&mut self) -> io::Result<()> {
        if matches!(self.mode, Mode::Receiver { .. }) || self.wake.is_some() {
            return Err(invalid());
        }
        if self.separate_station.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let next = if self.is_go() { AP } else { P2P_GO };
        if next == AP
            && matches!(
                self.setup.policy.shared_role,
                SharedRole::RequireGroupOwner(_)
            )
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let phy = hardware(&self.nl, self.phy)?;
        let station = query(&self.nl, self.parent)?;
        check_station(
            &station,
            (self.mode == Mode::Share).then(|| frequency(self.scan[0])),
        )?;
        let channels = permitted_channels(&phy);
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &channels,
        };
        let support = capabilities::ModeSupport::for_role(radio, self.mode, next);
        support.check()?;
        let allowed = radio.available(self.mode, next);
        if !allowed.contains(&self.scan[0]) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if self.mode == Mode::Share {
            support
                .combination
                .check(&station, || health::station_interval(&self.nl, self.parent))?;
        }
        if self.mode.is_shared() {
            self.handoff = radio.handoff(next, self.setup.policy.shared_role);
        }
        self.scan.retain(|ch| allowed.contains(ch));
        self.ap_role = next;
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::session::wifi) fn conventional_ap(&mut self) -> io::Result<()> {
        if self.separate_station.is_some() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let phy = hardware(&self.nl, self.phy)?;
        let device = Path::new("/sys/class/ieee80211").join(format!("phy{}/device", self.phy));
        let policy = Device::read(&device).card_policy(capabilities::tx_capabilities(&phy));
        if let SharedRole::RequireGroupOwner(model) = policy.shared_role {
            return Err(io::Error::other(format!(
                "conventional AP sharing can freeze {model} reception"
            )));
        }
        let station = query(&self.nl, self.parent)?;
        let radio = Radio {
            data: &phy,
            station: &station,
            channels: &self.scan,
        };
        let support = capabilities::ModeSupport::for_role(radio, Mode::Share, AP);
        support.check()?;
        support
            .combination
            .check(&station, || health::station_interval(&self.nl, self.parent))?;
        self.ap_role = AP;
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::session::wifi) fn passive_monitor(&self, channel: u8) -> io::Result<u32> {
        if !(self.mode == Mode::Share || matches!(self.mode, Mode::Receiver { .. }))
            || self.scan[0] != channel
        {
            return Err(io::Error::other("observer cannot use the trial channel"));
        }
        self.owner().passive_monitor(channel)
    }
}

// A passive observer only needs a monitor. Do not run AP admission,
// reserve a controller profile, or require management TX support.
pub(in crate::session::wifi) struct Observer {
    nl: Nl80211,
    pub parent: u32,
    pub phy: u32,
}

impl Observer {
    pub fn inspect(name: &str, channel: Option<u8>) -> io::Result<Self> {
        let (parent, phy) = report::inspect(name, None, |radio, _, _, parent| {
            // A connected observer will be released only after consent.
            // The monitor creation path checks again for an idle station.
            station_link(radio.station)?;
            if !radio.advertises(MONITOR) {
                return Err(io::Error::other("observer requires monitor mode"));
            }
            if radio.channels.is_empty() || channel.is_some_and(|ch| !radio.channels.contains(&ch))
            {
                return Err(io::Error::other("observer cannot use the target channel"));
            }
            let phy = number(radio.station, WIPHY).ok_or_else(invalid)?;
            Ok((parent, phy))
        })??;
        Ok(Self {
            nl: Nl80211::open()?,
            parent,
            phy,
        })
    }

    fn owner(&self) -> Owner<'_> {
        Owner {
            nl: &self.nl,
            parent: self.parent,
            phy: self.phy,
            mode: Mode::Dedicated(None),
        }
    }

    pub fn passive_monitor(&self, channel: u8) -> io::Result<u32> {
        self.owner().passive_monitor(channel)
    }

    pub fn tune_observer(&self, idx: u32, channel: u8) -> io::Result<()> {
        self.owner().tune_observer(idx, channel)
    }
}

struct Owner<'a> {
    nl: &'a Nl80211,
    parent: u32,
    phy: u32,
    mode: Mode,
}

impl Owner<'_> {
    fn passive_monitor(&self, channel: u8) -> io::Result<u32> {
        let shared = self.mode == Mode::Share;
        check_station(
            &query(self.nl, self.parent)?,
            shared.then_some(frequency(channel)),
        )?;
        let mut flags = Attributes::default();
        flags.put(3, &[]); // CONTROL, including ACKs
        flags.put(4, &[]); // OTHER_BSS, no ACTIVE flag
        let idx = self.create_with_monitor_flags(
            MONITOR,
            &format!("xax{}rx", self.phy),
            None,
            flags.bytes(),
        )?;
        // A connected observer follows the station. Never retune it.
        if !shared {
            self.tune_observer(idx, channel)?;
        } else if number(&query(self.nl, idx)?, FREQ).is_some_and(|freq| freq != frequency(channel))
        {
            return Err(io::Error::other("observer on the wrong shared channel"));
        }
        Ok(idx)
    }

    fn tune_observer(&self, idx: u32, channel: u8) -> io::Result<()> {
        const SET_CHANNEL: u8 = 65;
        let monitor = query(self.nl, idx)?;
        if self.mode.is_shared()
            || !permitted_channels(&hardware(self.nl, self.phy)?).contains(&channel)
            || number(&monitor, WIPHY) != Some(self.phy)
            || number(&monitor, IFTYPE) != Some(MONITOR)
        {
            return Err(io::Error::other(
                "observer cannot follow the wireless channel",
            ));
        }
        let station = query(self.nl, self.parent)?;
        if number(&station, WIPHY) != Some(self.phy) {
            return Err(station_changed());
        }
        check_station(&station, None)?;
        let mut attrs = Attributes::default();
        attrs.number(IFINDEX, idx);
        attrs.number(FREQ, frequency(channel));
        attrs.number(WIDTH, 1); // 20 MHz
        self.nl.apply(SET_CHANNEL, &attrs)?;
        let info = query(self.nl, idx)?;
        if number(&info, FREQ).is_some_and(|freq| freq != frequency(channel)) {
            return Err(io::Error::other("observer tuned to the wrong channel"));
        }
        Ok(())
    }

    fn create_with_monitor_flags(
        &self,
        role: u32,
        name: &str,
        mac: Option<&Mac>,
        flags: &[u8],
    ) -> io::Result<u32> {
        let mut attrs = Attributes::default();
        attrs.number(WIPHY, self.phy);
        attrs.number(IFTYPE, role);
        attrs.put(IFNAME, format!("{name}\0").as_bytes());
        // Closing this socket also removes both interfaces on errors and SIGKILL.
        attrs.put(SOCKET_OWNER, &[]);
        if role == MONITOR {
            // mac80211 defaults to OTHER_BSS and CONTROL. Keep the physical
            // radio's BSSID filtering enabled and leave ACKs to the AP.
            attrs.put(MONITOR_FLAGS, flags);
        }
        if let Some(mac) = mac {
            attrs.put(MAC, mac);
        }
        let reply = self.nl.query(NEW_INTERFACE, &attrs)?;
        let idx = number(&reply, IFINDEX).ok_or_else(invalid)?;
        if idx == 0
            || idx == self.parent
            || number(&reply, WIPHY) != Some(self.phy)
            || number(&reply, IFTYPE) != Some(role)
        {
            return Err(invalid());
        }
        // The Xbox-only udev rule keeps every interface on the USB radio
        // unmanaged. A dongle session must never run nmcli.
        if matches!(role, AP | P2P_GO) && !matches!(self.mode, Mode::Receiver { .. }) {
            nm::claim_ap(name, idx, role == P2P_GO)?;
            if number(&query(self.nl, idx)?, IFTYPE) != Some(role) {
                let mut attrs = Attributes::default();
                attrs.number(IFINDEX, idx);
                attrs.number(IFTYPE, role);
                self.nl.apply(SET_INTERFACE, &attrs)?;
            }
        }
        let info = query(self.nl, idx)?;
        let change = mac.filter(|addr| get(&info, MAC) != Some(addr.as_slice()));
        if matches!(role, AP | P2P_GO) {
            netlink::suppress_ap_addrgen(idx)?;
        }
        netlink::set_link(idx, true, change)?;
        let info = query(self.nl, idx)?;
        if number(&info, IFTYPE) != Some(role)
            || number(&info, WIPHY) != Some(self.phy)
            || mac.is_some_and(|addr| get(&info, MAC) != Some(addr))
        {
            return Err(io::Error::other(
                "driver did not accept the controller interface address",
            ));
        }
        Ok(idx)
    }
}

impl Plan {
    // A new owner socket is essential. The failed start must relinquish
    // both interfaces before another role can reserve either name.
    pub fn start_card(
        self,
        native: Mac,
        audio_fallback: Option<u8>,
        cancelled: impl Fn() -> io::Result<bool>,
    ) -> io::Result<(Interfaces, Vec<u8>, bool)> {
        let (name, mode, phy, parent, mac) = (
            self.name.clone(),
            self.mode,
            self.phy,
            self.parent,
            self.mac,
        );
        let adapt = self.setup.adapt;
        let (policy, tx, go) = (self.setup.policy, self.tx, self.is_go());
        let preference = self.preference.clone();
        let path = Path::new("/sys/class/net").join(&name);
        let link_before = connection(&path).ok();
        let scan = self.scan.clone();
        let separate = self.separate_station.is_some();
        let first = match self.start() {
            Ok(io) => return Ok((io, scan, go)),
            Err(e) if !separate && rejection(&e).is_some() => e,
            Err(e) => return Err(e),
        };
        roam::wait_for_removal(phy)?;
        if cancelled()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let Some(link_before) = link_before else {
            return Err(first);
        };
        if link_before != connection(&path)? {
            return Err(station_changed());
        }
        // Inspect the live station again without requesting another roam.
        let mut retry = Self::inspect(&name, mode, true)?;
        if retry.phy != phy
            || retry.parent != parent
            || retry.mac != native
            || retry.setup.policy != policy
            || retry.tx != tx
            || retry.roam.is_some()
            || retry.separate_station.is_some()
        {
            return Err(station_changed());
        }
        let (preferred, audio_fallback) = retry_target(&first, scan[0], audio_fallback);
        if let Some(ch) = audio_fallback {
            // A refused audio candidate gets one retry on the original
            // channel. Recheck it against the current role and permissions.
            if !matches!(mode, Mode::Independent | Mode::Dedicated(None))
                || !scan.contains(&ch)
                || ch == scan[0]
            {
                return Err(first);
            }
            if let Some(other) = retry.independent.take()
                && let Some((role, handoff)) = other.choose(&mut retry.scan, Some(ch))
            {
                retry.ap_role = role;
                retry.handoff = handoff;
            }
            if !retry.scan.contains(&ch) {
                return Err(station_changed());
            }
            prefer_channel(&mut retry.scan, ch);
            if retry.is_go() != go {
                retry.alternate_role()?;
            }
        } else if let Some(other) = retry.independent.take().filter(|_| adapt.role) {
            if let Some((role, handoff)) = other.after_refusal(&mut retry.scan, go, preferred)? {
                retry.ap_role = role;
                retry.handoff = handoff;
            }
        } else if !retry.scan.contains(&preferred) {
            return Err(station_changed());
        }
        if mode == Mode::Share
            && health::stalled_before_start(&retry.nl, parent, frequency(scan[0]))
        {
            return Err(io::Error::other(ReceptionStalled));
        }
        retry.use_saved(mac)?;
        retry.preference = preference;
        prefer_channel(&mut retry.scan, preferred);
        // A refused beacon or basic rate can be band-specific. Keep
        // the proven interface combination if a different band is legal.
        let channel = audio_fallback.or_else(|| {
            alternate_channel(mode, &retry.scan, &first)
                .filter(|_| adapt.channel && retry.is_go() == go)
        });
        if let Some(channel) = channel {
            retry.scan.retain(|&ch| ch != scan[0]);
            prefer_channel(&mut retry.scan, channel);
        } else if !adapt.role {
            return Err(first);
        } else if retry.is_go() == go
            && let Err(e) = retry.alternate_role()
        {
            return Err(if e.kind() == io::ErrorKind::Unsupported {
                first
            } else {
                e
            });
        }
        if cancelled()? {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if link_before != connection(&path)? {
            return Err(station_changed());
        }
        let go = retry.is_go();
        let role = if go { "P2P-GO" } else { "AP" };
        let scan = retry.scan.clone();
        eprintln!("{first}. Retrying once with {role} on channel {}.", scan[0]);
        Ok((retry.start()?, scan, go))
    }

    pub fn start(mut self) -> io::Result<Interfaces> {
        let channel = self.scan[0];
        let trial = self.handoff == nm::Handoff::AudioTrial;
        let monitor_name = format!("xax{}rx", self.phy);
        let watch = nm::StationWatch::new(std::mem::take(&mut self.handoff))
            .with_station(self.separate_station);
        if self.mode == Mode::Independent {
            watch.start(&self.name)?;
            watch.check()?;
            println!("Wi-Fi disconnected. Serving controllers independently until Wi-Fi connects.");
        }
        if !matches!(self.mode, Mode::Receiver { .. }) {
            // During profile reservation the station may roam or reconnect.
            // Recheck before even creating a conventional AP on an idle card.
            let station = query(&self.nl, self.parent)?;
            if number(&station, WIPHY) != Some(self.phy) {
                return Err(invalid());
            }
            let expected =
                (self.mode == Mode::Share).then(|| frequency(watch.station_channel(channel)));
            check_station(&station, expected)?;
            if let Some(wifi) = self.separate_station {
                let data = hardware(&self.nl, self.phy)?;
                let radio = Radio {
                    data: &data,
                    station: &station,
                    channels: &permitted_channels(&data),
                };
                let valid = if trial {
                    radio.audio_split_channel(wifi, channel)
                } else {
                    radio.separate_channel(wifi, self.setup.policy.shared_role) == Some(channel)
                };
                if !self.is_go() || !valid {
                    if trial {
                        return Err(super::super::shared_fallback(
                            "second channel no longer available",
                        ));
                    }
                    return Err(station_changed());
                }
            }
            if station_uses(&station, self.mac)? {
                return Err(io::Error::other("Wi-Fi address conflict during startup"));
            }
        }
        let diagnostics = self.setup.policy.diagnostics || super::super::diagnose::guiding();
        if diagnostics {
            self.nl.setup_diagnostics(true);
        }
        use crate::session::wifi::diagnose::{Step, step};
        step(Step::CreateAp);
        let ap = self
            .create(self.ap_role, &format!("xax{}ap", self.phy), Some(&self.mac))
            .map_err(|e| setup_error("cannot add temporary Xbox AP", None, e))?;
        step(Step::CreateMonitor);
        let monitor = self
            .create(MONITOR, &monitor_name, None)
            .map_err(|e| setup_error("cannot add companion monitor", None, e))?;
        let station = if self.mode.is_shared() {
            Station::shared(self.name, Some(monitor), watch)
        } else {
            Station::Exclusive
        };
        let channels = Channels {
            parent: self.parent,
            phy: self.phy,
            station,
            preference: self.preference,
            ap,
            ap_role: self.ap_role,
            mac: self.mac,
            channel: Arc::new(Mutex::new(self.scan[0])),
        };
        channels.check_parent(&self.nl, self.scan[0])?;
        let mut interfaces = Interfaces {
            policy: self.setup.policy,
            feedback: if self.setup.policy.feedback == Feedback::TryNl80211 {
                feedback::Listener::open(&self.nl, self.phy, ap, self.mac)
                    .inspect_err(|e| {
                        eprintln!("Optional nl80211 management TX status unavailable ({e})")
                    })
                    .ok()
            } else {
                None
            },
            nl: self.nl,
            channels,
            monitor,
        };
        step(Step::StartAp);
        interfaces
            .channels
            .start_ap(&interfaces.nl, channel, false, interfaces.policy)?;
        interfaces.check()?;
        if diagnostics {
            interfaces.nl.setup_diagnostics(false);
            let role = if self.ap_role == P2P_GO {
                "P2P-GO"
            } else {
                "AP"
            };
            let status = if interfaces.feedback.is_some() {
                "monitor and nl80211"
            } else {
                "monitor only"
            };
            session_info!(
                "Channel {channel} · {role} and monitor active · listening for TX status via {status}"
            );
        }
        Ok(interfaces)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::libc::{EBUSY, EINVAL, ENOBUFS, ENODEV, ENOSPC, EOPNOTSUPP, EPERM, ETIMEDOUT};

    #[test]
    fn only_definite_interface_or_beacon_rejections_allow_startup_fallback() {
        for errno in [
            EBUSY, EINVAL, ENOSPC, EOPNOTSUPP, ENOBUFS, ENODEV, EPERM, ETIMEDOUT,
        ] {
            let error = io::Error::from_raw_os_error(errno);
            assert!(rejection(&error).is_none());
            assert_eq!(
                rejection(&setup_error("AP", None, error)).is_some(),
                matches!(errno, EBUSY | EINVAL | ENOSPC | EOPNOTSUPP)
            );
        }
        for error in [
            station_changed(),
            io::Error::other(ReceptionStalled),
            io::ErrorKind::Interrupted.into(),
        ] {
            assert!(rejection(&error).is_none());
        }
    }

    #[test]
    fn generic_interface_refusal_keeps_the_role_retry_during_an_audio_trial() -> io::Result<()> {
        for errno in [EOPNOTSUPP, ENOSPC, EBUSY, EINVAL] {
            let error = |ch| setup_error("setup", ch, io::Error::from_raw_os_error(errno));
            let refusal = error(None);
            let (preferred, same_role) = retry_target(&refusal, 44, Some(36));
            assert_eq!((preferred, same_role), (36, None));
            for mode in [Mode::Independent, Mode::Dedicated(None)] {
                let adapt = RadioPolicy::CARD.adapt.for_mode(mode);
                assert!(adapt.role);
                assert_eq!(alternate_channel(mode, &[44, 36], &refusal), None);
            }
            // The other role might support neither original frequency.
            for (channels, expected) in [(vec![161, 36], [36, 161]), (vec![149, 161], [149, 161])] {
                let other = IndependentRole {
                    role: P2P_GO,
                    channels,
                    handoff: nm::Handoff::Release,
                };
                let mut scan = vec![36, 44];
                let (role, _) = other.after_refusal(&mut scan, false, preferred)?.unwrap();
                assert_eq!(role, P2P_GO);
                prefer_channel(&mut scan, preferred);
                assert_eq!(scan, expected);
            }
            assert_eq!(retry_target(&error(Some(44)), 44, Some(36)), (44, Some(36)));
            assert_eq!(retry_target(&refusal, 44, None), (44, None));
        }
        Ok(())
    }

    #[test]
    fn only_automatic_dedicated_beacons_can_try_another_permitted_channel() {
        let reject = |ch| setup_error("test", ch, io::Error::from_raw_os_error(EINVAL));
        let mode = Mode::Dedicated(None);
        let channels = [36, 40, 1, 6];
        assert_eq!(
            alternate_channel(mode, &channels, &reject(Some(36))),
            Some(1)
        );
        assert_eq!(
            alternate_channel(mode, &[36, 40], &reject(Some(36))),
            Some(40)
        );
        assert_eq!(alternate_channel(mode, &[36], &reject(Some(36))), None);
        assert_eq!(alternate_channel(mode, &channels, &reject(None)), None);
        for mode in [
            Mode::Share,
            Mode::Independent,
            Mode::Dedicated(Some(36)),
            Mode::Receiver {
                ifindex: 3,
                resume: None,
            },
        ] {
            assert_eq!(alternate_channel(mode, &channels, &reject(Some(36))), None);
        }
    }
}
