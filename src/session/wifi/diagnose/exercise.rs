// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Evidence for the guided movement test. Sample the decoded primary
//! controls at the maintenance tick. Only milestones leave this process.
use super::{Step, step, ui};
use crate::gamepad::{MainControls, Pad};
use std::time::{Duration, Instant};

#[derive(Default)]
enum Phase {
    #[default]
    Move,
    Rest,
    Return,
    Release,
}

#[derive(Default)]
pub(super) struct Exercise {
    phase: Phase,
    reports: u64,
    previous: MainControls,
    since: Option<Instant>,
    last_change: Option<Instant>,
}

impl Exercise {
    // Continue the existing 12-second guided test, then sit through the
    // Series idle loss (~8.4 s) and require a second burst and release.
    pub fn observe(
        &mut self,
        now: Instant,
        reports: u64,
        pad: &Pad,
        deadline: &mut Instant,
    ) -> bool {
        let fresh = reports > self.reports;
        self.reports = reports;
        let controls = pad.main_controls();
        let neutral = !controls.changed(&MainControls::default());
        let moved = fresh && !neutral && controls.changed(&self.previous);
        if moved || neutral {
            self.previous = controls;
        }
        match self.phase {
            Phase::Move | Phase::Return if moved => {
                // Use the same two-second activity horizon as the samples.
                // A burst, a held control or a clock jump cannot span a gap.
                if self
                    .last_change
                    .replace(now)
                    .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(2))
                {
                    self.since = Some(now);
                }
                let returning = matches!(self.phase, Phase::Return);
                let required = Duration::from_secs(if returning { 4 } else { 12 });
                if now.duration_since(*self.since.get_or_insert(now)) < required {
                    return false;
                }
                if returning {
                    self.phase = Phase::Release;
                    ui::action(
                        "Release the controls",
                        "Checking that input returns to neutral.",
                    );
                } else {
                    step(Step::Motion);
                    self.phase = Phase::Rest;
                    ui::action(
                        "Release the controls and wait",
                        "Leave the controller on and still for 12 seconds, until prompted.",
                    );
                }
            }
            Phase::Rest => {
                // A change-only pad can be silent after the release. The
                // session watchdog continues to verify the association.
                if !neutral || (self.since.is_none() && !fresh) {
                    self.since = None;
                    return false;
                }
                if now.duration_since(*self.since.get_or_insert(now)) < Duration::from_secs(12) {
                    return false;
                }
                step(Step::Idle);
                self.phase = Phase::Return;
                ui::action(
                    "Move both sticks again",
                    "Keep moving for at least 4 seconds, until prompted.",
                );
            }
            Phase::Release if fresh && neutral => {
                step(Step::Resume);
                return true;
            }
            _ => return false,
        }
        self.since = None;
        self.last_change = None;
        *deadline = now + Duration::from_secs(20);
        false
    }
}
