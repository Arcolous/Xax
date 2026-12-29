// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Entries on the private Xbox AP. A pairing hint can precede a slot,
//! and U-APSD can keep a station briefly after its slot is released.
//! Only an acknowledged NEW_STATION gives us ownership of an entry.
use super::{
    Air, ControllerDelivery, Event, Evidence, Kind, Mac, Session, Wifi, Wireless, diagnose, mark,
    tx_rejected,
};
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};

// If the kernel might have created an entry without confirming it, tear
// down the socket-owned AP. Never adopt or delete an unknown entry.
fn station_add_uncertain(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::Interrupted | io::ErrorKind::InvalidData
    ) || error.raw_os_error() == Some(nix::libc::ENOBUFS)
}

pub(super) fn refused(e: io::Error) -> io::Result<Admission> {
    use nix::libc::{EAGAIN, EBUSY, EEXIST, ENOSPC};
    // Only a definite per-station rejection is recoverable. Other errors
    // can indicate a lost interface or leave kernel ownership uncertain.
    let admission = match e.raw_os_error() {
        _ if super::unsupported(&e) => Admission::Unsupported,
        Some(EAGAIN | EBUSY | EEXIST | ENOSPC) => Admission::Deferred,
        _ => return Err(e),
    };
    eprintln!("Could not add Xbox AP station ({e}).");
    Ok(admission)
}

// The slot, link key and all ordinary output are released immediately.
// After a U-APSD submission, keep only the station until the deadline
// so its next poll can release the queued frame. Never submit it twice.
pub(super) struct PowerOff {
    frame: Option<Vec<u8>>,
    driver_rate: bool,
    until: Instant,
}

pub(super) enum Admission {
    Ready,
    Unsupported,
    Deferred,
}

// At most one additional player can be waiting for a kernel station ACK.
// The session remains the sole owner of the station table and of admission.
pub(super) type Installer = super::super::worker::Worker<(Mac, u16), io::Result<()>, Pending>;

pub(super) struct Pending {
    peer: Mac,
    aid: u16,
    started: Instant,
    cancelled: bool,
}

#[derive(Default)]
pub(super) struct Stations {
    pub(super) replies: super::reply_station::Station,
    pub(super) installer: Option<Installer>,
    pub(super) owned: BTreeMap<Mac, u16>,
    pub(super) hint: Option<Mac>,
    pub(super) power_offs: BTreeMap<Mac, PowerOff>,
}

impl Stations {
    fn pending(&self) -> Option<&Pending> {
        self.installer.as_ref()?.pending.as_ref()
    }

    pub(super) fn next_aid(&self) -> io::Result<u16> {
        (1..=2007)
            .find(|id| {
                self.pending().is_none_or(|p| p.aid != *id)
                    && !self.owned.values().any(|used| used == id)
                    && !self.replies.reserves(*id)
            })
            .ok_or_else(|| io::Error::other("no free Xbox AP association ID"))
    }

    pub(super) fn installing(&self) -> bool {
        self.pending().is_some()
    }

    pub(super) fn add(&mut self, io: &impl Air, peer: Mac) -> io::Result<()> {
        self.add_with(io, peer, io.policy().delivery)
    }

    fn add_with(
        &mut self,
        io: &impl Air,
        peer: Mac,
        delivery: ControllerDelivery,
    ) -> io::Result<()> {
        // A slot can be reassigned while its old owner's power-off is pending.
        let aid = self.next_aid()?;
        io.station_with(peer, Some(aid), delivery)?;
        self.owned.insert(peer, aid);
        Ok(())
    }

    pub(super) fn remove(&mut self, io: &impl Air, peer: Mac) -> io::Result<()> {
        if self.owned.contains_key(&peer) {
            match io.station(peer, None) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e),
            }
            self.owned.remove(&peer);
        }
        Ok(())
    }

    fn finish_power_off(&mut self, io: &impl Air, peer: Mac) -> io::Result<()> {
        self.power_offs.remove(&peer);
        self.remove(io, peer)
    }

    pub(super) fn prepare_hint(
        &mut self,
        io: &impl Air,
        peer: Mac,
        window: Instant,
    ) -> io::Result<bool> {
        if let Some(station) = self.hint {
            return Ok(station == peer);
        }
        if self.owned.contains_key(&peer) || self.pending().is_some_and(|p| p.peer == peer) {
            return Ok(false);
        }
        if let Err(e) = self.add(io, peer) {
            mark(Evidence::Enrollment {
                state: diagnose::Milestone::StationUnavailable,
                errno: e.raw_os_error(),
            });
            if station_add_uncertain(&e) {
                return Err(e);
            }
            eprintln!("Temporary station unavailable ({e}). Keeping ordinary replies.");
            return Ok(false);
        }
        self.hint = Some(peer);
        // The pairing window can close while waiting for NEW_STATION.
        if Instant::now() >= window {
            self.release_hint(io)?;
            return Ok(false);
        }
        diagnose::milestone(diagnose::Milestone::StationPrepared);
        Ok(true)
    }

    pub(super) fn release_hint(&mut self, io: &impl Air) -> io::Result<()> {
        if let Some(peer) = self.hint {
            self.remove(io, peer)?;
            self.hint = None;
        }
        Ok(())
    }

    pub(super) fn admit(
        &mut self,
        io: &impl Air,
        peer: Mac,
        delivery: ControllerDelivery,
        playing: bool,
    ) -> io::Result<Admission> {
        if self.pending().is_some_and(|p| p.peer == peer)
            || (delivery == ControllerDelivery::DriverUapsd && self.replies.blocks(peer))
        {
            return Ok(Admission::Deferred);
        }
        if delivery == ControllerDelivery::DriverUapsd {
            // A plain temporary entry lacks the U-APSD queue attributes.
            if self.hint == Some(peer) && io.policy().delivery != delivery {
                self.release_hint(io)?;
            }
            // The session has admitted this address. Transfer a matching
            // pairing entry, or install one even on a saved reconnect.
            if self.hint == Some(peer) {
                self.hint = None;
            }
            if self.owned.contains_key(&peer) {
                return Ok(Admission::Ready);
            }
            if playing {
                if self.installing() {
                    return Ok(Admission::Deferred);
                }
                let aid = self.next_aid()?;
                let installer = match &mut self.installer {
                    Some(worker) => worker,
                    None => match io.station_installer() {
                        Ok(worker) => self.installer.insert(worker),
                        // No request reached the kernel. Leave existing players
                        // alone and wait for another association request.
                        Err(e) => {
                            eprintln!("Cannot start Xbox station installer ({e}).");
                            return Ok(Admission::Deferred);
                        }
                    },
                };
                installer.submit(
                    (peer, aid),
                    Pending {
                        peer,
                        aid,
                        started: Instant::now(),
                        cancelled: false,
                    },
                )?;
                return Ok(Admission::Deferred);
            }
            if let Err(e) = self.add_with(io, peer, delivery) {
                return refused(e);
            }
        } else if self.hint == Some(peer) {
            self.release_hint(io)?;
        }
        Ok(Admission::Ready)
    }

    pub(super) fn invalidate(&mut self, peer: Mac) {
        if let Some(p) = self.installer.as_mut().and_then(|w| w.pending.as_mut())
            && p.peer == peer
        {
            p.cancelled = true;
        }
    }

    fn finish(&mut self, wait: bool) -> io::Result<Option<(Pending, Admission)>> {
        let Some(installer) = &mut self.installer else {
            return Ok(None);
        };
        let Some((pending, result)) = installer.result(wait)? else {
            return Ok(None);
        };
        let admission = match result {
            Ok(()) => {
                self.owned.insert(pending.peer, pending.aid);
                Admission::Ready
            }
            Err(e) => refused(e)?,
        };
        Ok(Some((pending, admission)))
    }

    pub(super) fn cancel_install(&mut self, io: &impl Air) -> io::Result<()> {
        if let Some((pending, Admission::Ready)) = self.finish(true)? {
            self.remove(io, pending.peer)?;
        }
        Ok(())
    }

    pub(super) fn release_peer(&mut self, io: &impl Air, peer: Mac) -> io::Result<()> {
        if !self.power_offs.contains_key(&peer) {
            self.remove(io, peer)?;
        }
        Ok(())
    }

    // STOP_AP already dropped the station table. Queued U-APSD commands
    // belong to that AP and cannot follow a pad to another channel.
    pub(super) fn ap_stopped(&mut self) {
        debug_assert!(self.hint.is_none());
        self.power_offs
            .retain(|peer, _| !self.owned.contains_key(peer));
        self.owned.clear();
    }

    // The AP survives suspend. Remove every station before handing it off.
    pub(super) fn drain(&mut self, io: &impl Air) -> io::Result<()> {
        self.cancel_install(io)?;
        while let Some(&peer) = self.owned.keys().next() {
            self.remove(io, peer)?;
        }
        Ok(())
    }

    pub(super) fn queue_power_off(&mut self, peer: Mac, frame: Vec<u8>, driver_rate: bool) {
        self.power_offs.insert(
            peer,
            PowerOff {
                frame: Some(frame),
                driver_rate,
                until: Instant::now() + Duration::from_millis(250),
            },
        );
    }

    // Return true only when this frame belongs to the retiring link.
    pub(super) fn consume_power_off(
        &mut self,
        io: &impl Air,
        peer: Mac,
        kind: &Kind<'_>,
        now: Instant,
    ) -> io::Result<bool> {
        if let Some(off) = self.power_offs.get_mut(&peer) {
            // The key is gone. Use only the wake timing, never process
            // input or let the old session survive a new association.
            match kind {
                Kind::Data(header, body) if header[1] & 0x40 == 0 || body.len() < 16 => {
                    return Ok(true);
                }
                Kind::Poll { .. } | Kind::Data(..) if now < off.until => {
                    // The retiring controller's optional station may still be
                    // draining in the background while other players continue.
                    if self.replies.blocks(peer) {
                        return Ok(true);
                    }
                    let Some(frame) = &off.frame else {
                        return Ok(true);
                    };
                    match io.transmit(frame, false, off.driver_rate) {
                        Ok(()) => {
                            if self.owned.contains_key(&peer) {
                                off.frame = None;
                            } else {
                                self.finish_power_off(io, peer)?;
                            }
                            println!("Sent power-off to the unpaired controller");
                        }
                        Err(e) if tx_rejected(&e) => (),
                        Err(e) if super::unsupported(&e) => {
                            self.finish_power_off(io, peer)?;
                            eprintln!(
                                "Power-off refused ({e}). Turn off the unpaired controller manually."
                            );
                        }
                        Err(e) => return Err(e),
                    }
                    return Ok(true);
                }
                Kind::Pair { .. }
                | Kind::Associate { .. }
                | Kind::Reassociate
                | Kind::Disconnect => {
                    self.finish_power_off(io, peer)?;
                }
                _ => (),
            }
        }
        Ok(false)
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    pub(super) fn complete_install(&mut self, now: Instant) -> io::Result<()> {
        let Some((pending, admission)) = self.r.stations.finish(false)? else {
            return Ok(());
        };
        let peer = pending.peer;
        let channel = self.r.channel();
        // A request may have expired, been cancelled, or lost its slot while
        // the kernel was busy. Recheck both permission and the delivery plan.
        let current = self
            .r
            .adaptive
            .as_ref()
            .map_or(self.r.io.policy().delivery, |a| {
                a.select(peer, channel).delivery()
            });
        let invited = self.pair.candidate == Some(peer);
        if !pending.cancelled
            && (!invited
                || (self.bonds.invited(peer, now) && !self.r.delivery.waiting_for_sync(now)))
            && now.saturating_duration_since(pending.started) < super::super::ASSOCIATION_INTERVAL
            && self.bonds.admits(peer, now)
            && current == ControllerDelivery::DriverUapsd
        {
            match admission {
                Admission::Ready => (),
                Admission::Unsupported => {
                    let Some(adaptive) =
                        self.r.adaptive.as_mut().filter(|a| a.permissions.delivery)
                    else {
                        return Ok(());
                    };
                    adaptive.station_refused(peer, channel);
                }
                Admission::Deferred => return Ok(()),
            }
            self.handle(Some(Event::Associate(peer)), now)?;
            if invited && self.clients.existing_slot(peer).is_some() {
                self.pairing_associated(now)?;
            }
        }
        if self.clients.existing_slot(peer).is_none() {
            self.r.stations.remove(&self.r.io, peer)?;
        }
        Ok(())
    }

    pub(super) fn expire_power_offs(&mut self, now: Instant) -> io::Result<()> {
        let expired: Vec<_> = self
            .r
            .stations
            .power_offs
            .iter()
            .filter_map(|(&mac, off)| (now >= off.until).then_some((mac, off.frame.is_some())))
            .collect();
        for (mac, missed) in expired {
            self.r.stations.finish_power_off(&self.r.io, mac)?;
            if missed {
                eprintln!(
                    "Unpaired controller missed the power-off request. Turn it off manually."
                );
                self.r.disassociate(mac)?;
            }
        }
        Ok(())
    }
}
