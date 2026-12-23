//! Project the inputs to the policy and role selectors. Rebuild synthetic
//! nl80211 records offline, with no raw payloads or network identifiers.
use super::*;
use capabilities::{ModeSupport, SUPPORTED_COMMANDS, SharedStart, supports_command};
use combinations::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Serialize, Deserialize)]
struct Combination {
    interfaces: u32,
    channels: u32,
    match_beacon: bool,
    limits: Vec<(u32, Vec<u16>)>,
}

fn types(list: &[u8]) -> Vec<u16> {
    [STATION, AP, MONITOR, P2P_GO]
        .into_iter()
        .map(|t| t as u16)
        .filter(|t| get(list, *t).is_some())
        .collect()
}

fn flags(types: &[u16]) -> Attributes {
    let mut fields = Attributes::default();
    for &ty in types {
        fields.put(ty, &[]);
    }
    fields
}

impl Combination {
    fn read(data: &[u8]) -> Self {
        Self {
            interfaces: number(data, 2).unwrap_or_default(),
            channels: number(data, 4).unwrap_or_default(),
            match_beacon: get(data, 3).is_some(),
            limits: attributes(get(data, 1).unwrap_or_default())
                .map(|(_, limit)| {
                    (
                        number(limit, 1).unwrap_or_default(),
                        types(get(limit, 2).unwrap_or_default()),
                    )
                })
                .collect(),
        }
    }

    fn encode(&self) -> Attributes {
        let mut combination = Attributes::default();
        let mut limits = Attributes::default();
        for (max, roles) in &self.limits {
            let mut limit = Attributes::default();
            limit.number(1, *max);
            limit.put(2, flags(roles).bytes());
            limits.put(1, limit.bytes());
        }
        combination.put(1, limits.bytes());
        combination.number(2, self.interfaces);
        combination.number(4, self.channels);
        if self.match_beacon {
            combination.put(3, &[]);
        }
        combination
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Physical {
    index: u16,
    id: Option<u32>,
    khz: Vec<(u32, u32)>,
    limits: Vec<Combination>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(in crate::session::wifi) struct Fixture {
    #[serde(default)]
    pub receiver: bool,
    pub report: Value,
    pub tx: TxCapabilities,
    revision: Option<u16>,
    types: Vec<u16>,
    software: Vec<u16>,
    commands: Option<Vec<u8>>,
    frames: Vec<(u16, u16)>,
    pub channels: Vec<u8>,
    limits: Vec<Combination>,
    radios: Option<Vec<Physical>>,
    radio_mask: Option<u32>,
    pub mhz: Option<u32>,
    width: Option<u32>,
    beacon_tu: Option<u16>,
    pub up: Option<bool>,
}

pub(in crate::session::wifi) fn capture(name: &str, receiver: Option<u32>) -> io::Result<Fixture> {
    report::inspect(name, receiver, |radio, device, nl, parent| {
        let mut fixture = Fixture::read(radio, device, receiver);
        fixture.up = interface_up(&Path::new("/sys/class/net").join(name)).ok();
        if fixture.mhz.is_some() {
            fixture.beacon_tu = health::station_interval(nl, parent);
        }
        fixture
    })
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::session::wifi) struct Selection {
    #[serde(default)]
    pub receiver: bool,
    pub driver_uapsd: bool,
    #[serde(default)]
    pub driver_rate: bool,
    #[serde(default)]
    pub prepare_first_pairing: bool,
    #[serde(default)]
    pub retry_missed_pairing: bool,
    #[serde(default)]
    pub adaptive_setup: bool,
    pub can_test_uapsd: bool,
    pub require_go: bool,
    pub shared_go: Option<bool>,
    pub dedicated: bool,
    // Schema 1 already records support. Only GO-only cards need a role override.
    #[serde(default)]
    pub dedicated_go: bool,
    pub extended_monitor: bool,
    pub try_nl80211: bool,
    pub monitor_retry: [bool; 2],
    pub temporary_station: [bool; 2],
}

impl Fixture {
    fn read(radio: Radio<'_>, device: &Path, receiver: Option<u32>) -> Self {
        let data = radio.data;
        let multi = radio.multi();
        let kind = if multi {
            WIPHY_INTERFACE_COMBINATIONS
        } else {
            COMBINATIONS
        };
        let station = station_link(radio.station).unwrap_or_default();
        let mode = receiver.map_or(Mode::Dedicated(None), |ifindex| Mode::Receiver {
            ifindex,
            resume: None,
        });
        let report = report::build_for(radio, device, mode);
        let rev = if report["hardware"]["bus"] == "usb" {
            "../bcdDevice"
        } else {
            "revision"
        };
        let revision = fs::read_to_string(device.join(rev))
            .ok()
            .and_then(|s| u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok());
        let collect = |kind| values(data, kind).flat_map(types).collect();
        let mut frames = Vec::new();
        for role in [AP as u16, P2P_GO as u16] {
            for frame in [0x10u16, 0x30, 0x50, 0x70, 0xa0] {
                if values(data, TX_FRAME_TYPES)
                    .flat_map(|list| values(list, role))
                    .flat_map(|list| values(list, FRAME_TYPE))
                    .any(|v| v == frame.to_ne_bytes())
                {
                    frames.push((role, frame));
                }
            }
        }
        Self {
            receiver: receiver.is_some(),
            report,
            revision,
            tx: capabilities::tx_capabilities(data),
            types: collect(SUPPORTED),
            software: collect(SOFTWARE),
            commands: get(data, SUPPORTED_COMMANDS).map(|_| {
                [
                    NEW_INTERFACE,
                    START_AP,
                    SET_BSS,
                    netlink::FRAME,
                    NEW_STATION,
                ]
                .into_iter()
                .filter(|cmd| supports_command(data, *cmd))
                .collect()
            }),
            frames,
            channels: radio.channels.to_vec(),
            limits: values(data, kind)
                .flat_map(attributes)
                .map(|(_, c)| Combination::read(c))
                .collect(),
            radios: multi.then(|| {
                values(data, WIPHY_RADIOS)
                    .flat_map(attributes)
                    .map(|(index, r)| Physical {
                        index,
                        id: number(r, RADIO_INDEX),
                        khz: values(r, RADIO_FREQ_RANGE)
                            .filter_map(|f| Some((number(f, 1)?, number(f, 2)?)))
                            .collect(),
                        limits: values(r, RADIO_INTERFACE_COMBINATION)
                            .map(Combination::read)
                            .collect(),
                    })
                    .collect()
            }),
            radio_mask: number(radio.station, VIF_RADIO_MASK),
            mhz: number(station, FREQ),
            width: number(station, WIDTH),
            beacon_tu: None,
            up: None,
        }
    }

    pub fn policy(&self) -> RadioPolicy {
        let hw = &self.report["hardware"];
        let bus = serde_json::from_value(hw["bus"].clone()).ok();
        let id = |field: &str| {
            hw[field].as_str().map(|s| {
                if bus == Some(super::super::hardware::Bus::Pci) {
                    format!("0x{s}")
                } else {
                    s.to_owned()
                }
            })
        };
        let device = Device {
            driver: self.report["driver"].as_str().map(str::to_owned),
            bus,
            vendor: id("vendor"),
            product: id("product"),
        };
        if self.receiver {
            device.receiver_defaults()
        } else {
            device.card_policy(self.tx)
        }
    }

    pub fn selection(&self) -> Selection {
        let mut data = Attributes::default();
        data.put(SUPPORTED, flags(&self.types).bytes());
        data.put(SOFTWARE, flags(&self.software).bytes());
        if let Some(commands) = &self.commands {
            let mut cmds = Attributes::default();
            for &cmd in commands {
                cmds.number(1, cmd.into());
            }
            data.put(SUPPORTED_COMMANDS, cmds.bytes());
        }
        for &(role, frame) in &self.frames {
            let mut list = Attributes::default();
            let mut frames = Attributes::default();
            frames.put(FRAME_TYPE, &frame.to_ne_bytes());
            list.put(role, frames.bytes());
            data.put(TX_FRAME_TYPES, list.bytes());
        }
        let mut limits = Attributes::default();
        for combo in &self.limits {
            limits.put(1, combo.encode().bytes());
        }
        if let Some(radios) = &self.radios {
            data.put(WIPHY_INTERFACE_COMBINATIONS, limits.bytes());
            for phy in radios {
                let mut radio = Attributes::default();
                if let Some(id) = phy.id {
                    radio.number(RADIO_INDEX, id);
                }
                for &(start, end) in &phy.khz {
                    let mut range = Attributes::default();
                    range.number(1, start);
                    range.number(2, end);
                    radio.put(RADIO_FREQ_RANGE, range.bytes());
                }
                for combo in &phy.limits {
                    radio.put(RADIO_INTERFACE_COMBINATION, combo.encode().bytes());
                }
                let mut list = Attributes::default();
                list.put(phy.index, radio.bytes());
                data.put(WIPHY_RADIOS, list.bytes());
            }
        } else {
            data.put(COMBINATIONS, limits.bytes());
        }
        let mut station = Attributes::default();
        for (id, v) in [
            (VIF_RADIO_MASK, self.radio_mask),
            (FREQ, self.mhz),
            (WIDTH, self.width),
        ] {
            if let Some(n) = v {
                station.number(id, n);
            }
        }
        let radio = Radio {
            data: data.bytes(),
            station: station.bytes(),
            channels: &self.channels,
        };
        let policy = self.policy();
        let mode = if self.mhz.is_some() {
            Mode::Share
        } else {
            Mode::Independent
        };
        let shared = ModeSupport::for_policy(radio, mode, policy);
        let shared_go = match self.mhz {
            Some(mhz) => shared
                .shared_start(radio, policy, mhz, || self.beacon_tu)
                .ok()
                .and_then(|start| match start {
                    SharedStart::Current(role) => Some(role),
                    SharedStart::Separate { .. } => Some(P2P_GO),
                    SharedStart::Roam(choices) => choices.first().map(|c| c.role),
                }),
            None => shared.check().ok().map(|_| shared.role),
        }
        .map(|role| role == P2P_GO);
        // Offline selection needs only the role. Admission on the live
        // device always checks the actual ifindex and driver.
        let dedicated_mode = if self.receiver {
            Mode::Receiver {
                ifindex: 0,
                resume: None,
            }
        } else {
            Mode::Dedicated(None)
        };
        let dedicated = ModeSupport::for_policy(radio, dedicated_mode, policy);
        let can_dedicate = dedicated.check().is_ok();
        let setup = plan::Setup::resolve(
            if self.receiver { dedicated_mode } else { mode },
            policy,
            self.tx,
        );
        Selection {
            receiver: self.receiver,
            adaptive_setup: setup.adapt.delivery,
            driver_uapsd: policy.delivery == ControllerDelivery::DriverUapsd,
            driver_rate: policy.driver_rate,
            prepare_first_pairing: policy.prepare_first_pairing,
            retry_missed_pairing: policy.retry_missed(setup.adapt.pairing),
            can_test_uapsd: policy.diagnostics && self.tx.new_station && self.tx.ap_uapsd,
            require_go: matches!(policy.shared_role, SharedRole::RequireGroupOwner(_)),
            shared_go: if self.receiver { None } else { shared_go },
            dedicated: can_dedicate,
            dedicated_go: can_dedicate && dedicated.role == P2P_GO,
            extended_monitor: policy.monitor == super::super::hardware::MonitorLayout::Extended,
            try_nl80211: policy.feedback == Feedback::TryNl80211,
            monitor_retry: setup.pairing.map(|s| {
                matches!(
                    s,
                    pairing::Support::MonitorRetry | pairing::Support::Station
                )
            }),
            temporary_station: setup.pairing.map(|s| s == pairing::Support::Station),
        }
    }
}

#[cfg(test)]
pub(in crate::session::wifi) fn simulated() -> Fixture {
    use super::tests::{combination, profile, radio};
    let mut group = combination(&[(1, &[STATION]), (1, &[P2P_GO])], 2, 2);
    group.put(3, &[]);
    let ap = combination(&[(1, &[STATION]), (1, &[AP])], 2, 1);
    let mut data = capabilities::tests::advertise(
        radio(&[&ap, &group], true),
        &[STATION, AP, MONITOR, P2P_GO],
        None,
    );
    data.put(SSID, b"secret-network");
    data.put(MAC, &[0x7e, 2, 3, 4, 5, 6]);
    let mut station = Attributes::default();
    station.put(IFNAME, b"secret-interface");
    station.put(SSID, b"secret-station");
    station.number(FREQ, 5180);
    let mut card = Fixture::read(
        Radio {
            station: station.bytes(),
            ..profile(data.bytes())
        },
        Path::new("/nonexistent"),
        None,
    );
    card.report["driver"] = serde_json::json!("iwlwifi");
    card.tx = TxCapabilities {
        new_station: true,
        ap_uapsd: true,
        basic_rates: [true, true],
    };
    card.beacon_tu = Some(100);
    card
}

#[cfg(test)]
pub(in crate::session::wifi) fn simulated_dedicated_go() -> Fixture {
    let mut fixture = simulated();
    fixture.report["driver"] = "generic".into();
    fixture.mhz = None;
    fixture.frames.retain(|&(role, _)| role == P2P_GO as u16);
    fixture
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn schema_one_preserves_dedicated_support_and_defaults_to_ap() {
        let mut fixture = simulated();
        for supported in [true, false] {
            let selection = fixture.selection();
            let mut json = serde_json::to_value(selection).unwrap();
            assert_eq!(json["dedicated"], supported);
            json.as_object_mut().unwrap().remove("dedicated_go");
            assert_eq!(
                serde_json::from_value::<Selection>(json).unwrap(),
                selection
            );
            fixture.types.retain(|&t| t != MONITOR as u16);
        }
    }

    #[test]
    fn diagnostic_rebuilds_inputs_and_recomputes_vendor_and_role_decisions() {
        let original = simulated();
        let encoded = serde_json::to_string(&original).unwrap();
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("126,2,3,4,5,6"));
        let mut fixture: Fixture = serde_json::from_str(&encoded).unwrap();
        assert_eq!(fixture.selection(), original.selection());
        assert!(fixture.selection().driver_uapsd);
        fixture.tx.new_station = false;
        assert!(!fixture.selection().driver_uapsd);
        assert_eq!(fixture.selection().temporary_station, [false; 2]);
        fixture.report["driver"] = serde_json::json!("mt7921e");
        fixture.report["hardware"] =
            serde_json::json!({"bus":"pci","vendor":"14c3","product":"0616"});
        let policy = fixture.selection();
        assert!(policy.require_go && policy.dedicated && !policy.dedicated_go);
        assert_eq!(policy.shared_go, Some(true));
        fixture.beacon_tu = Some(200);
        assert_eq!(fixture.selection().shared_go, None);
        fixture.report["hardware"]["product"] = serde_json::json!("7961");
        assert_eq!(fixture.selection().shared_go, Some(false));
        fixture.types.retain(|&t| t != MONITOR as u16);
        assert!(!fixture.selection().dedicated);
        assert_eq!(fixture.selection().shared_go, None);
    }
}
