use super::{Bonds, Clients, Endpoint, Link, Session};
use crate::{
    control_socket,
    metadata::Layout,
    status::{self, Capabilities, Device, Snapshot, State},
};
use std::time::Instant;

impl Endpoint {
    fn snapshot(&self, slot: u8, index: u8, now: Instant) -> status::Endpoint {
        let pad = self.pad.as_ref();
        status::Endpoint {
            index,
            name: self.name.clone(),
            event_path: pad.and_then(|p| p.event_path.clone()),
            vendor_id: self.identity.map(|i| format!("{:04x}", i.vendor())),
            product_id: self.identity.map(|i| format!("{:04x}", i.product())),
            firmware: self.identity.map(|i| {
                let [a, b, c, d] = i.firmware();
                format!("{a}.{b}.{c}.{d}")
            }),
            battery: self.battery.status(),
            capabilities: pad
                .map(|pad| &pad.profile)
                .filter(|p| !matches!(p.layout, Layout::Chatpad | Layout::Headset))
                .map(|p| Capabilities {
                    rumble: p.rumble,
                    paddles: p.paddles.is_some(),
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
                    // Hello sets the name until reset. A failed uinput bind can clear
                    // identity for retry while headset audio continues to work.
                    accessories: client
                        .endpoints
                        .range(1..)
                        .filter(|(_, ep)| !ep.name.is_empty())
                        .map(|(&index, ep)| ep.snapshot(slot, index, now))
                        .collect(),
                }
            })
            .collect()
    }
}

impl<R: super::Wireless> Session<'_, R> {
    pub(super) fn snapshot(&self, now: Instant) -> Snapshot {
        let pair = &self.pair;
        let pairing_seconds = if pair.accepts(now) {
            let left = pair.until.duration_since(now);
            left.as_secs() + u64::from(left.subsec_nanos() != 0)
        } else {
            0
        };
        let devices = self.clients.devices(&self.bonds, now);
        let usb = self.r.usb_stats();
        Snapshot {
            transport: Some(if usb.is_some() {
                status::Transport::DirectUsb
            } else {
                status::Transport::Wifi
            }),
            global_rumble: self.bonds.global_rumble,
            channel: Some(self.r.channel()),
            channel_optimization: self.optimizer.as_ref().map(|opt| opt.snapshot(now)),
            usb,
            offline: self.archive.offline(now),
            connected: devices
                .iter()
                .filter(|d| d.state == State::Connected)
                .count(),
            pairing: pairing_seconds > 0,
            pairing_seconds,
            pairing_restart_seconds: pair.restart_seconds(now),
            pairing_feedback: pair.feedback.clone(),
            devices,
        }
    }
}
