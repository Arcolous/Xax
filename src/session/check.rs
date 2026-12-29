// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Short, connection-scoped controller actions. The session keeps servicing
//! input and Linux force-feedback requests between pulses.
use super::{Endpoint, Route, SYSTEM, Session, metadata::Layout, stop_rumble};
use std::{
    io,
    time::{Duration, Instant},
};

pub(super) const STEADY: u8 = 1;
const BLINK_FAST: u8 = 2;
const FLASH_DURATION: Duration = Duration::from_secs(4);
const STEP: Duration = Duration::from_millis(550);

// GIP motor order is left trigger, right trigger, low grip, high grip.
// Keep every pulse bounded even if the wireless link drops during a check.
const IDENTIFY: &[[u8; 9]] = &[[0, 15, 0, 0, 60, 60, 20, 15, 1]];
const MOTOR_TEST: &[[u8; 9]] = &[
    [0, 15, 0, 0, 70, 0, 40, 0, 0],
    [0, 15, 0, 0, 0, 70, 40, 0, 0],
    [0, 15, 65, 0, 0, 0, 40, 0, 0],
    [0, 15, 0, 65, 0, 0, 40, 0, 0],
];

pub(super) struct ControllerCheck {
    flash_until: Option<Instant>,
    // Includes the current pulse. Empty for light-only identification.
    pulses: &'static [[u8; 9]],
    due: Instant,
}

pub(super) enum GamepadAction {
    Identify,
    TestRumble,
    PowerOff,
}

impl<R: super::Wireless> Session<'_, R> {
    pub(super) fn gamepad_action(
        &mut self,
        target: &str,
        action: GamepadAction,
        now: Instant,
    ) -> io::Result<String> {
        let Some(mac) = self.saved_target(target) else {
            return Err(io::Error::other(
                "use a connected controller slot or saved device ID",
            ));
        };
        let Some((&id, client)) = self
            .clients
            .0
            .iter_mut()
            .find(|(_, c)| c.mac == mac && c.connected())
        else {
            return Err(io::Error::other(
                "controller is offline or still connecting",
            ));
        };
        let ep = client
            .endpoints
            .get_mut(&0)
            .ok_or_else(|| io::Error::other("controller is not ready"))?;
        let profile = ep
            .pad
            .as_ref()
            .map(|p| p.profile)
            .filter(|p| p.layout == Layout::Gamepad)
            .ok_or_else(|| io::Error::other("device is not a ready gamepad"))?;
        if ep.check.is_some() || self.trigger_test.owns(id) {
            return Err(io::Error::other("controller check already in progress"));
        }
        let identify = match action {
            GamepadAction::Identify => true,
            GamepadAction::TestRumble => false,
            GamepadAction::PowerOff => {
                if !ep.gamepad_ready() {
                    return Err(io::Error::other("controller is not ready"));
                }
                // Keep the bond and let the normal departure event retire the slot.
                let packet = client
                    .power_off()
                    .ok_or_else(|| io::Error::other("no primary device"))?;
                self.r.gip(id, mac, true, &packet)?;
                client.next_full_power = None;
                return Ok(format!("Slot {id}: power-off requested. Pairing retained."));
            }
        };
        let flash = identify && profile.led;
        let vibrate = profile.rumble && self.bonds.rumble_enabled(mac);
        let (pulses, action) = match (identify, flash, vibrate) {
            (false, _, true) => (
                MOTOR_TEST,
                "Testing left grip, right grip, left trigger, then right trigger",
            ),
            (true, true, true) => (IDENTIFY, "Flashing light and pulsing grips"),
            (true, true, false) => (&[][..], "Flashing light only"),
            (true, false, true) => (IDENTIFY, "Pulsing grips only"),
            _ if profile.rumble => {
                return Err(io::Error::other(
                    "rumble is disabled. Check global and device settings",
                ));
            }
            _ => {
                return Err(io::Error::other(
                    "controller does not support the requested feedback",
                ));
            }
        };
        let route = Route {
            id,
            index: 0,
            transmit: &|data, delivery| self.r.submit_gip(id, mac, true, data, delivery),
        };
        if flash {
            ep.light(&route, BLINK_FAST)?;
        }
        if let Some(first) = pulses.first()
            && let Err(e) = ep.rumble(&route, first)
        {
            if flash {
                ep.light(&route, STEADY)?;
            }
            return Err(e);
        }
        let duration = if identify {
            Duration::from_secs(2)
        } else {
            STEP
        };
        ep.check = Some(ControllerCheck {
            flash_until: flash.then_some(now + FLASH_DURATION),
            pulses,
            due: now + duration,
        });
        Ok(format!("Slot {id}: {action}."))
    }
}

impl Endpoint {
    pub(super) fn light(&mut self, route: &Route, mode: u8) -> io::Result<()> {
        self.send(route, 10, SYSTEM, &[0, mode, 20])
    }

    pub(super) fn tick_check(
        &mut self,
        route: &Route,
        now: Instant,
        enabled: bool,
    ) -> io::Result<bool> {
        let Some(check) = &mut self.check else {
            return Ok(false);
        };
        let owns_motors = !check.pulses.is_empty();
        if check.flash_until.is_some_and(|end| now >= end) {
            self.restore_outputs(route, owns_motors)?;
        } else if owns_motors && (!enabled || now >= check.due) {
            if !enabled || check.pulses.len() == 1 {
                // Release the motors to games while the light keeps flashing.
                check.pulses = &[];
                if check.flash_until.is_none() {
                    self.check = None;
                }
                self.rumble(route, &stop_rumble())?;
            } else {
                check.pulses = &check.pulses[1..];
                check.due = now + STEP;
                let next = check.pulses[0];
                self.rumble(route, &next)?;
            }
        }
        Ok(owns_motors)
    }

    pub(super) fn restore_outputs(&mut self, route: &Route, stop_motors: bool) -> io::Result<()> {
        let light = if self.check.take().is_some_and(|c| c.flash_until.is_some()) {
            self.light(route, STEADY)
        } else {
            Ok(())
        };
        if stop_motors {
            self.stop_vibration(route)?;
        }
        light
    }
}
