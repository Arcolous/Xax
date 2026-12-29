// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One interactive controller test. Reuse the normal authentication,
//! power-off and sleep paths. Never request suspend or open pairing.
use super::*;

pub(super) fn test(name: &str, mode: Mode, pause: bool, stop: &AtomicBool) -> io::Result<()> {
    if Path::new(power::SLEEP).try_exists()? || crate::watch::dongle_present(&usb::adapters()?) {
        return Err(io::Error::other(
            "need an awake computer with no Xbox receiver",
        ));
    }
    let plan = Plan::with_wake(name, mode, false)?;
    crate::check_inputs()?;
    if pause {
        nm::require_reset()?;
    }
    run(
        plan,
        name,
        (&format!("wifi:{name}"), None),
        Start::TestWake,
        pause,
        stop,
        Role::Supplement,
    )?
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Interrupted,
            "wake test ended before completion",
        )
    })?;
    println!(
        "The same saved controller resumed encrypted input. A reconnect alone cannot identify what woke the PC."
    );
    Ok(())
}

impl Wifi<socket::Socket> {
    pub(super) fn into_interfaces(mut self) -> io::Result<interface::Interfaces> {
        self.stations.drain(&self.io)?;
        Ok(self.io.interfaces)
    }
}

impl<T: Air> Session<'_, Wifi<T>> {
    // An undelivered power-off could cause an immediate unrelated wake.
    // An empty queue proves submission only, not receipt by the pad.
    pub(super) fn wake_ready(&self) -> io::Result<()> {
        if !self.r.stopping || self.pair.opened_at.is_some() || self.pair.candidate.is_some() {
            return Err(io::Error::other("sleep preparation did not close pairing"));
        }
        if self
            .r
            .peers
            .values()
            .any(|p| p.tx_failure.get().is_some() || p.shutdown_pending())
        {
            return Err(io::Error::other(
                "controller shutdown commands still pending",
            ));
        }
        Ok(())
    }
}

#[derive(PartialEq)]
enum Stage {
    Initial,
    Ready(Mac),
    Reconnecting(Mac),
    Complete,
}

pub(super) struct Trial {
    stage: Stage,
    deadline: Instant,
}

impl Trial {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            stage: Stage::Initial,
            deadline: now + Duration::from_secs(90),
        }
    }

    fn controller<T: Air>(session: &Session<Wifi<T>>) -> io::Result<Option<Mac>> {
        let mut peers = session.clients.0.values().filter(|c| {
            c.input_ready()
                && c.retirement().is_none()
                && session.bonds.paired().contains_key(&c.mac)
        });
        let first = peers.next().map(|c| c.mac);
        if peers.next().is_some() {
            return Err(io::Error::other(
                "use only one saved controller for the wake test",
            ));
        }
        Ok(first)
    }

    // Called at the power polling interval, never on the packet path.
    pub(super) fn observe<T: Air>(
        &mut self,
        session: &Session<Wifi<T>>,
        now: Instant,
    ) -> io::Result<bool> {
        if now >= self.deadline {
            let message = match self.stage {
                Stage::Reconnecting(_) => {
                    "no fresh encrypted input from the same controller after resume"
                }
                Stage::Initial => "no encrypted input from a saved controller before suspend",
                Stage::Ready(_) => {
                    "no sleep request detected. Check the installed xax-sleep.service"
                }
                Stage::Complete => return Ok(true),
            };
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        if let Some(mac) = Self::controller(session)? {
            match self.stage {
                Stage::Initial => {
                    self.stage = Stage::Ready(mac);
                    self.deadline = now + Duration::from_secs(90);
                    println!(
                        "Encrypted input received. Suspend manually within 90 seconds. Wait 5 seconds asleep, then turn on the same controller. If still asleep after 15 seconds, wake manually. Move a stick after resume."
                    );
                }
                Stage::Ready(peer) | Stage::Reconnecting(peer) if peer != mac => {
                    return Err(io::Error::other(
                        "a different controller connected during the wake test",
                    ));
                }
                Stage::Reconnecting(_) => self.stage = Stage::Complete,
                _ => {}
            }
        }
        Ok(self.stage == Stage::Complete)
    }

    pub(super) fn ready<T: Air>(&self, session: &Session<Wifi<T>>) -> io::Result<()> {
        if Self::controller(session)?.map(Stage::Ready).as_ref() != Some(&self.stage) {
            return Err(io::Error::other(
                "wake test needs an active saved controller before suspend",
            ));
        }
        Ok(())
    }

    pub(super) fn resumed(&mut self, now: Instant) -> io::Result<()> {
        let Stage::Ready(peer) = self.stage else {
            return Err(io::Error::other("unexpected resume during wake test"));
        };
        self.stage = Stage::Reconnecting(peer);
        self.deadline = now + Duration::from_secs(45);
        Ok(())
    }

    pub(super) fn reconnect(
        mut self,
        interfaces: interface::Interfaces,
        mac: Mac,
        channel: u8,
        shared: bool,
        port: &str,
        stop: &AtomicBool,
    ) -> io::Result<()> {
        // A fresh packet socket and empty session rule out stale packets,
        // old input flags, counter state and keys from before suspend.
        let channels = interfaces.channels.clone();
        let io = socket::Socket::bind(interfaces, mac)?;
        let mut radio = Wifi::new(mac, vec![channel], io);
        radio.shared = shared;
        let mut status = status::Server::bind(port)?;
        let mut session = Session::new(&mut radio, false, Instant::now(), Bonds::open(mac)?);
        session.read_only = true;
        self.resumed(Instant::now())?;
        println!(
            "Xbox AP still present on channel {channel}. Waiting 45 seconds for fresh encrypted input."
        );
        channels.guard(Role::Supplement, None, &mut None, |guard| {
            session.listen(stop, guard, None, &mut status, |s, now| {
                self.observe(s, now)
            })
        })?;
        if self.stage != Stage::Complete {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "wake test interrupted before reconnect",
            ));
        }
        Ok(())
    }
}
