// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::{Bonds, Client, Clients, Endpoint, Link, Pairing, Session};
use crate::{
    control_socket, device_name,
    metadata::Layout,
    status::{self, Capabilities, Device, Snapshot, State},
    wire::Mac,
};
use serde::{Deserialize, Serialize};
use std::time::Instant;

// Device IDs belong on the authorized control socket, never in public status.
// Keep this reply small even with a full radio and long diagnostic histories.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ControllerList {
    pub driver_version: Option<String>,
    pub channel: Option<u8>,
    pub read_only: bool,
    pub global_rumble: bool,
    pub pairing_seconds: u64,
    pub restart_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resync_seconds: Option<u64>,
    pub feedback: Option<status::PairingFeedback>,
    pub controllers: Vec<Controller>,
    // Older drivers only report connected controllers.
    pub paired: Option<Vec<PairedDevice>>,
    #[serde(default)]
    pub approvals: Vec<PendingApproval>,
    #[serde(default)]
    pub headsets: Vec<Headset>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PairedDevice {
    pub id: Mac,
    pub name: String,
    pub nickname: Option<String>,
    pub state: PairedState,
    pub rumble: bool,
    pub accessory_keep_awake: Option<bool>,
    pub chatpad: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PairedState {
    Offline,
    Pending,
    Connected(u8),
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PendingApproval {
    pub slot: u8,
    pub kind: status::Permission,
    pub request: String,
    pub vendor: u16,
    pub product: u16,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Headset {
    pub slot: u8,
    pub index: u8,
    pub name: String,
    pub control_id: String,
    pub mutes: Option<crate::accessory::Mutes>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Rates {
    pub wake_hz: u32,
    pub input_hz: u32,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Controller {
    pub id: Mac,
    pub slot: u8,
    pub name: String,
    pub nickname: Option<String>,
    pub battery: Option<status::Battery>,
    pub signal_dbm: Option<i8>,
    pub rates: Option<Rates>,
    pub firmware: Option<String>,
    pub profile: Option<u8>,
    pub accessories: Vec<String>,
    pub layout: Layout,
    pub led: bool,
    pub rumble: Option<bool>,
    pub checking: bool,
}

impl Endpoint {
    fn firmware(&self) -> Option<String> {
        let [a, b, c, d] = self.identity?.firmware();
        Some(format!("{a}.{b}.{c}.{d}"))
    }

    fn snapshot(&self, slot: u8, index: u8, now: Instant) -> status::Endpoint {
        let pad = self.pad.as_ref();
        status::Endpoint {
            index,
            name: self.name.clone(),
            event_path: pad.and_then(|p| p.event_path.clone()),
            vendor_id: self.identity.map(|i| format!("{:04x}", i.vendor())),
            product_id: self.identity.map(|i| format!("{:04x}", i.product())),
            firmware: self.firmware(),
            battery: self.battery.status(),
            capabilities: pad
                .map(|pad| &pad.profile)
                .filter(|p| !matches!(p.layout, Layout::Chatpad | Layout::Headset))
                .map(|p| Capabilities {
                    rumble: p.rumble,
                    paddles: p.paddles.is_some(),
                    paddle_input: self.paddle_input,
                    share: p.share || p.overflow_share,
                    wheel_force: p.wheel_force,
                    flight_leds: self.lights.is_some(),
                }),
            last_activity_seconds_ago: pad
                .and_then(|pad| pad.last_activity())
                .map(|last| now.saturating_duration_since(last).as_secs()),
            profile: pad.and_then(|pad| pad.profile_slot()),
            audio: self.audio.as_ref().map(|a| a.status()),
            control_id: self
                .control
                .as_ref()
                .map(|_| control_socket::id(slot, index)),
        }
    }
}

impl Client {
    fn accessories(&self) -> impl Iterator<Item = (&u8, &Endpoint)> {
        // Hello sets the name until reset. A failed uinput bind can clear
        // identity for retry while headset audio continues to work.
        self.endpoints
            .range(1..)
            .filter(|(_, ep)| !ep.name.is_empty())
    }
}

impl Clients {
    pub(super) fn devices(&self, bonds: &Bonds, now: Instant) -> Vec<Device> {
        self.0
            .iter()
            .map(|(&slot, client)| {
                let primary = client.endpoints.get(&0);
                let authenticating =
                    primary.is_some_and(|ep| ep.security.is_some() || ep.start_request.is_some());
                let state = match client.link {
                    Link::Open { .. } if authenticating => State::Authenticating,
                    Link::Open { .. } => State::Identifying,
                    Link::KeyInstalled { .. } => State::Encrypting,
                    Link::Encrypted if client.enrolling.is_some() && client.approval.is_some() => {
                        State::AwaitingApproval
                    }
                    Link::Encrypted if primary.is_some_and(|ep| ep.start_request.is_some()) => {
                        State::Starting
                    }
                    Link::Encrypted if client.connected() => State::Connected,
                    Link::Encrypted => State::Identifying,
                };
                let issuer = if client.link == Link::Encrypted {
                    client
                        .enrolling
                        .or_else(|| bonds.credential(client.mac))
                        .map(|b| b.issuer)
                } else {
                    None
                };
                Device {
                    issuer,
                    approval: client.approval.as_ref().map(|p| p.info.clone()),
                    chatpad_enabled: (issuer == Some(crate::trust::Issuer::Unknown))
                        .then_some(client.chatpad == Some(true)),
                    rumble_enabled: state == State::Connected && bonds.rumble_enabled(client.mac),
                    accessory_keep_awake: (state == State::Connected)
                        .then(|| bonds.keep_awake_enabled(client.mac)),
                    slot,
                    nickname: bonds
                        .nickname(client.mac)
                        .filter(|_| state == State::Connected)
                        .map(str::to_owned),
                    encrypted: client.link == Link::Encrypted,
                    state,
                    authentication: primary.and_then(|ep| ep.auth_version),
                    signal_dbm: client.rx_stats.dbm(),
                    wireless: Some(client.wireless(now)),
                    associated_seconds: now.saturating_duration_since(client.associated).as_secs(),
                    endpoint: primary
                        .map(|ep| ep.snapshot(slot, 0, now))
                        .unwrap_or_default(),
                    accessories: client
                        .accessories()
                        .map(|(&index, ep)| ep.snapshot(slot, index, now))
                        .collect(),
                }
            })
            .collect()
    }
}

impl Pairing {
    fn seconds(&self, now: Instant) -> u64 {
        if !self.accepts(now) {
            return 0;
        }
        let left = self.until.duration_since(now);
        left.as_secs() + u64::from(left.subsec_nanos() != 0)
    }
}

impl<R: super::Wireless> Session<'_, R> {
    // Share model selection and connection state with `xax paired`. Never
    // serialize the bond itself (which includes the credential fingerprint).
    pub(super) fn paired_devices(&self) -> impl Iterator<Item = PairedDevice> {
        self.bonds.paired().iter().map(|(&id, saved)| {
            let bond = saved.bond;
            let mut name = device_name::hello(bond.vendor, bond.product, true);
            let mut chatpad = saved.chatpad;
            let state = match self.clients.existing_slot(id) {
                Some(slot) if self.clients.0[&slot].connected() => {
                    let client = &self.clients.0[&slot];
                    if let Some(ep) = client.endpoints.get(&0)
                        && !ep.name.is_empty()
                    {
                        name.clone_from(&ep.name);
                    }
                    if self.read_only {
                        chatpad = client.chatpad;
                    }
                    PairedState::Connected(slot)
                }
                Some(_) => PairedState::Pending,
                None => PairedState::Offline,
            };
            PairedDevice {
                id,
                name,
                nickname: saved.nickname.clone(),
                state,
                rumble: !saved.rumble_disabled,
                accessory_keep_awake: Some(!saved.keep_awake_disabled),
                chatpad: (bond.issuer == crate::trust::Issuer::Unknown)
                    .then_some(chatpad == Some(true)),
            }
        })
    }

    pub(super) fn controllers(&self, now: Instant) -> ControllerList {
        let mut approvals = Vec::new();
        let mut headsets = Vec::new();
        for (&slot, client) in &self.clients.0 {
            if let Some(prompt) = &client.approval
                && let Some(request) = prompt.pending(slot, now)
            {
                approvals.push(request);
            }
            // A wireless headset can be the primary device. It must not
            // increment the controller badge or acquire gamepad actions.
            if client.connected() {
                for (&index, ep) in &client.endpoints {
                    if let Some(audio) = &ep.audio
                        && ep.control.is_some()
                    {
                        headsets.push(Headset {
                            slot,
                            index,
                            name: ep.name.clone(),
                            control_id: control_socket::id(slot, index),
                            mutes: audio.mixer.mutes(now),
                        });
                    }
                }
            }
        }
        let controllers = self
            .clients
            .0
            .iter()
            .filter(|(_, client)| client.connected())
            .filter_map(|(&slot, client)| {
                let ep = client.endpoints.get(&0)?;
                let pad = ep.pad.as_ref()?;
                let profile = pad.profile;
                if matches!(
                    profile.layout,
                    Layout::Headset | Layout::Chatpad | Layout::Unbound
                ) {
                    return None;
                }
                let saved = self.bonds.paired().get(&client.mac)?;
                Some(Controller {
                    id: client.mac,
                    slot,
                    name: ep.name.clone(),
                    nickname: saved.nickname.clone(),
                    battery: ep.battery.status(),
                    signal_dbm: client.rx_stats.dbm(),
                    rates: client.rx_stats.rates(now),
                    firmware: ep.firmware(),
                    profile: pad.profile_slot(),
                    accessories: client
                        .accessories()
                        .map(|(_, ep)| ep.name.clone())
                        .collect(),
                    layout: profile.layout,
                    led: profile.led,
                    rumble: (profile.rumble || profile.wheel_force)
                        .then_some(!saved.rumble_disabled),
                    checking: ep.check.is_some() || self.trigger_test.owns(slot),
                })
            })
            .collect();
        ControllerList {
            driver_version: Some(crate::VERSION.into()),
            channel: Some(self.r.channel()),
            read_only: self.read_only,
            global_rumble: self.bonds.global_rumble,
            pairing_seconds: self.pair.seconds(now),
            restart_seconds: self.pair.restart_seconds(now),
            resync_seconds: self.pair.resync_seconds(now),
            feedback: self.pair.feedback.clone(),
            controllers,
            paired: Some(self.paired_devices().collect()),
            approvals,
            headsets,
        }
    }

    pub(super) fn snapshot(&self, now: Instant) -> Snapshot {
        let pair = &self.pair;
        let pairing_seconds = pair.seconds(now);
        let devices = self.clients.devices(&self.bonds, now);
        let usb = self.r.usb_stats();
        Snapshot {
            driver_version: Some(crate::VERSION.into()),
            wifi_service: None,
            input_timing: self.input_timing,
            timing_profile: self.r.timing_profile(),
            live_controllers: self.r.live_controllers(),
            transport: Some(if usb.is_some() {
                status::Transport::DirectUsb
            } else {
                status::Transport::Wifi
            }),
            global_rumble: self.bonds.global_rumble,
            channel: Some(self.r.channel()),
            channel_optimization: self.optimizer.as_ref().map(|opt| opt.snapshot(now)),
            passive_channel: self.passive.as_ref().map(|p| p.stats),
            usb,
            offline: self.archive.offline(now),
            connected: devices
                .iter()
                .filter(|d| d.state == State::Connected)
                .count(),
            pairing: pairing_seconds > 0,
            pairing_seconds,
            pairing_restart_seconds: pair.restart_seconds(now),
            pairing_resync_seconds: pair.resync_seconds(now),
            pairing_feedback: pair.feedback.clone(),
            devices,
        }
    }
}
