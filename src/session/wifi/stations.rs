//! Entries on the private Xbox AP. A pairing hint can precede a slot,
//! and U-APSD can keep a station briefly after its slot is released.
//! Only an acknowledged NEW_STATION gives us ownership of an entry.
use super::{
    Air, ControllerDelivery, Evidence, Kind, Mac, Session, Wifi, Wireless, diagnose, mark,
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

#[derive(Default)]
pub(super) struct Stations {
    pub(super) owned: BTreeMap<Mac, u16>,
    pub(super) hint: Option<Mac>,
    pub(super) power_offs: BTreeMap<Mac, PowerOff>,
}

impl Stations {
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
        let aid = (1..=2007)
            .find(|id| !self.owned.values().any(|used| used == id))
            .ok_or_else(|| io::Error::other("no free Xbox AP association ID"))?;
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
        if self.owned.contains_key(&peer) {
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
        id: u8,
        peer: Mac,
        delivery: ControllerDelivery,
    ) -> io::Result<Admission> {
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
            if !self.owned.contains_key(&peer)
                && let Err(e) = self.add_with(io, peer, delivery)
            {
                if station_add_uncertain(&e) {
                    return Err(e);
                }
                eprintln!("Slot {id} · Could not add Xbox AP station ({e}).");
                return Ok(if super::unsupported(&e) {
                    Admission::Unsupported
                } else {
                    Admission::Deferred
                });
            }
        } else if self.hint == Some(peer) {
            self.release_hint(io)?;
        }
        Ok(Admission::Ready)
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
