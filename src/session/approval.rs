// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! A prompt belongs to a single live, encrypted association. A response can
//! neither follow a reused slot nor turn into permission for another key.
mod notification;
#[cfg(test)]
mod tests;

use super::wifi::diagnose::{Milestone, milestone, save_failed};
use super::{
    Bond, Endpoint, Link, Mac, PairingFeedback, RequestTimer, Route, SYSTEM, Session, Wireless,
};
use crate::status::{Approval, Permission};
use notification::Notification;
use std::{
    io::{self, Write},
    os::linux::net::SocketAddrExt,
    task::Poll,
    time::{Duration, Instant},
};

pub(super) struct Prompt {
    pub info: Approval,
    bond: Bond,
    until: Instant,
    next_poll: Instant,
    sent: bool,
    notification: Option<Notification>,
}

impl Prompt {
    pub(super) fn pending(
        &self,
        slot: u8,
        now: Instant,
    ) -> Option<super::snapshot::PendingApproval> {
        (now < self.until).then(|| super::snapshot::PendingApproval {
            slot,
            kind: self.info.kind,
            request: self.info.request.clone(),
            vendor: self.bond.vendor,
            product: self.bond.product,
        })
    }

    fn new(kind: Permission, bond: Bond, until: Instant) -> io::Result<Self> {
        let mut nonce = [0; 8];
        openssl::rand::rand_bytes(&mut nonce)?;
        Ok(Self {
            info: Approval {
                kind,
                request: crate::hex(&nonce),
            },
            bond,
            until,
            next_poll: Instant::now(),
            sent: false,
            notification: None,
        })
    }

    fn poll(&mut self, slot: u8, now: Instant, read_only: bool) -> Option<bool> {
        if now < self.next_poll || now >= self.until {
            return None;
        }
        self.next_poll = now + Duration::from_millis(100);
        if !self.sent {
            self.sent = true;
            let title = match self.info.kind {
                Permission::Device => "Approve wireless device?",
                Permission::Chatpad => "Allow Chatpad keyboard input?",
            };
            let scope = if read_only {
                "For this connection only. "
            } else {
                ""
            };
            let body = format!(
                "{}\n{scope}Slot {slot} · {:04x}:{:04x} · Request {}",
                self.info.kind.warning(),
                self.bond.vendor,
                self.bond.product,
                self.info.request
            );
            self.notification = Notification::show(title, &body, self.until - now)
                .inspect_err(|e| eprintln!("Xax notification unavailable ({e})"))
                .ok();
        }
        let answer = match self.notification.as_mut()?.poll() {
            Ok(Poll::Pending) => return None,
            Ok(Poll::Ready(answer)) => answer,
            Err(_) => None,
        };
        self.notification = None;
        answer
    }
}

impl Endpoint {
    fn release(&mut self, route: &Route) -> io::Result<()> {
        let (Some(identity), Some((profile, data))) = (self.identity, self.held.take()) else {
            return Err(io::Error::other("device left during approval"));
        };
        self.defer_activation = false;
        self.battery.identify(identity);
        self.activate(route, identity, None, profile, &data)
    }
}

impl<R: Wireless> Session<'_, R> {
    // This runs only after an authenticated, replay-checked protected frame.
    pub(super) fn check_approval(&mut self, slot: u8, now: Instant) -> io::Result<()> {
        let client = self.clients.0.get_mut(&slot).unwrap();
        let (kind, bond, until) = if let Some(bond) = client.enrolling {
            if !client.endpoints.get(&0).is_some_and(|ep| ep.held.is_some())
                || self.pair.candidate != Some(client.mac)
                || !self.bonds.invited(client.mac, now)
            {
                return Ok(());
            }
            (Permission::Device, bond, self.pair.until)
        } else {
            if !client.endpoints.range(1..).any(|(_, ep)| ep.held.is_some()) {
                client.approval = None;
                return Ok(());
            }
            let Some(bond) = self.bonds.credential(client.mac) else {
                return Ok(());
            };
            (Permission::Chatpad, bond, now + Duration::from_secs(60))
        };
        if client.approval.is_some() || now >= until {
            return Ok(());
        }
        let prompt = Prompt::new(kind, bond, until)?;
        println!(
            "Slot {slot} ({:04x}:{:04x}) · {}",
            bond.vendor,
            bond.product,
            prompt.info.instructions("")
        );
        client.approval = Some(prompt);
        if kind == Permission::Device {
            milestone(Milestone::ApprovalRequired);
            self.pair.feedback = Some(PairingFeedback::AwaitingApproval);
            self.report_approval();
        }
        Ok(())
    }

    pub(super) fn report_approval(&mut self) {
        if let Some(peer) = &mut self.pair.waiter
            && let Some(prompt) = self.clients.0.values().find_map(|c| {
                c.approval
                    .as_ref()
                    .filter(|p| p.info.kind == Permission::Device)
            })
        {
            let suffix = peer
                .local_addr()
                .ok()
                .and_then(|addr| {
                    let port = addr.as_abstract_name()?.strip_prefix(b"xax.adapter.")?;
                    Some(format!(" --port {}", std::str::from_utf8(port).ok()?))
                })
                .unwrap_or_default();
            let _ = writeln!(
                peer,
                "INFO Device {:04x}:{:04x}. {}",
                prompt.bond.vendor,
                prompt.bond.product,
                prompt.info.instructions(&suffix)
            );
        }
    }

    pub(super) fn poll_approvals(&mut self, now: Instant) {
        let mut response = None;
        for (&id, client) in &mut self.clients.0 {
            let Some(prompt) = &mut client.approval else {
                continue;
            };
            if now >= prompt.until && prompt.info.kind == Permission::Chatpad {
                // No decision. Stay off and suppress repeat prompts until reconnect.
                client.chatpad = Some(false);
                client.approval = None;
            } else if let Some(allow) = prompt.poll(id, now, self.read_only) {
                response = Some((prompt.info.request.clone(), allow));
                break;
            }
        }
        if let Some((code, allow)) = response {
            match self.decide(&code, allow, Instant::now()) {
                Ok(message) => println!("{message}"),
                Err(e) => eprintln!("Xax approval failed ({e})"),
            }
        }
    }

    pub(super) fn decide(&mut self, code: &str, allow: bool, now: Instant) -> io::Result<String> {
        let expired = || io::Error::other("unknown or expired request. Check xax status");
        let (&id, client) =
            self.clients
                .0
                .iter_mut()
                .find(|(_, client)| {
                    client.link == Link::Encrypted
                        && client.approval.as_ref().is_some_and(|p| {
                            now < p.until && p.info.request.eq_ignore_ascii_case(code)
                        })
                })
                .ok_or_else(expired)?;
        let mac = client.mac;
        let prompt = client.approval.as_ref().unwrap();
        let bond = prompt.bond;
        if prompt.info.kind == Permission::Chatpad {
            if self.bonds.credential(mac) != Some(bond) || client.enrolling.is_some() {
                return Err(expired());
            }
            return self.set_chatpad(mac, allow);
        }
        if self.read_only
            || client.enrolling != Some(bond)
            || self.pair.candidate != Some(mac)
            || now >= self.pair.until
            || !self.bonds.needs_approval(mac, bond, now)
        {
            return Err(expired());
        }
        if !allow {
            self.end_pairing(PairingFeedback::Denied)?;
            return Ok("Device denied. No new pairing was saved.".into());
        }

        // Commit before exposing anything to Linux. A replacement controller
        // must never inherit a previous player's input handle or preferences.
        if let Err(e) = self.bonds.approve(mac, bond, now) {
            save_failed(&e);
            self.end_pairing(PairingFeedback::Failed)?;
            return Err(e);
        }
        milestone(Milestone::Saved);
        self.reconnects.take(mac);
        client.history = Default::default();
        client.enrolling = None;
        client.approval = None;
        self.pair.feedback = Some(PairingFeedback::Verifying);
        let route = Route {
            id,
            index: 0,
            transmit: &|data, delivery| self.r.submit_gip(id, mac, true, data, delivery),
        };
        let ep = client.endpoints.get_mut(&0).unwrap();
        if let Err(e) = ep.release(&route) {
            self.remove(id, "failed to start approved device")?;
            return Err(e);
        }
        if client.connected() {
            self.pair.finish(PairingFeedback::Paired {
                slot: id,
                name: client.endpoints[&0].name.clone(),
            });
        }
        Ok(format!("Approved device in slot {id}. Chatpad is off."))
    }

    pub(super) fn set_chatpad(&mut self, mac: Mac, enabled: bool) -> io::Result<String> {
        // Manual --saved sessions only borrow the original adapter's profile.
        let state = if enabled { "on" } else { "off" };
        if self.read_only {
            if !self
                .bonds
                .credential(mac)
                .is_some_and(|bond| bond.issuer == crate::trust::Issuer::Unknown)
                || !self
                    .clients
                    .0
                    .values()
                    .any(|c| c.mac == mac && c.link == Link::Encrypted && c.enrolling.is_none())
            {
                return Err(io::Error::other(
                    "expected a connected user-approved device",
                ));
            }
            self.apply_chatpad(mac, enabled)?;
            return Ok(format!("Chatpad {state} for this connection only."));
        }
        if let Err(e) = self.bonds.set_chatpad(mac, enabled) {
            // Enforce a committed revocation even if directory sync failed.
            if !enabled
                && self
                    .bonds
                    .paired()
                    .get(&mac)
                    .is_some_and(|saved| saved.chatpad == Some(false))
            {
                self.apply_chatpad(mac, false)?;
            }
            return Err(e);
        }
        self.apply_chatpad(mac, enabled)?;
        Ok(format!("Chatpad {state} for {}.", crate::hex(&mac)))
    }

    fn apply_chatpad(&mut self, mac: Mac, enabled: bool) -> io::Result<()> {
        let Some((&id, client)) = self
            .clients
            .0
            .iter_mut()
            .find(|(_, c)| c.mac == mac && c.link == Link::Encrypted && c.enrolling.is_none())
        else {
            return Ok(());
        };
        client.chatpad = Some(enabled);
        client.approval = None;
        for (&index, ep) in client
            .endpoints
            .range_mut(1..)
            .filter(|(_, ep)| ep.is_chatpad)
        {
            let route = Route {
                id,
                index,
                transmit: &|data, delivery| self.r.submit_gip(id, mac, true, data, delivery),
            };
            if enabled && ep.held.is_some() {
                ep.release(&route)?;
            } else if !enabled && ep.held.is_none() {
                // Dropping the endpoint closes UHID immediately. Require fresh
                // protected metadata before a future grant can reopen it.
                *ep = Endpoint {
                    identity: ep.identity,
                    protected: true,
                    request: Some(RequestTimer::new(Instant::now())),
                    ..Endpoint::default()
                };
                if let Err(e) = ep.send(&route, 4, SYSTEM, &[]) {
                    eprintln!("Slot {id}.{index} could not request Chatpad metadata ({e})");
                }
            }
        }
        Ok(())
    }
}
