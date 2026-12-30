// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! An Xbox One motor command can compete with a second pad's stereo stream.
//! Keep the normal wake and retry paths for every write that still matters.
use super::super::reply_station::STREAM_HOLDOFF;
use super::{Command, CommandKind, EMPTY_INTERVAL, Outbound, Peer};
use crate::gamepad::RUMBLE_TICK_MS;
use std::time::{Duration, Instant};

// Leave several real wakes to renew before the original effect runs out.
const RENEW_BEFORE: Duration = Duration::from_millis(48);

#[derive(Default)]
pub(super) struct SharedRumble {
    sent: Option<Instant>,
    playing: Option<([u8; 4], Instant)>,
}

impl SharedRumble {
    pub(super) fn submitted(&mut self, cmd: &Command, now: Instant, combined: bool) {
        if combined {
            // Playback on this same controller invalidates the two roles.
            *self = Self::default();
        } else if let CommandKind::Rumble {
            endpoint: 0,
            steady,
            expires,
            ..
        } = cmd.kind
        {
            self.sent = Some(now);
            self.playing = steady.zip(expires);
        }
    }

    pub(super) fn hold_renewal(&self, cmd: &mut Command, now: Instant) -> bool {
        let Some((levels, until)) = self.playing else {
            return false;
        };
        if let CommandKind::Rumble {
            steady: Some(next),
            expires: Some(end),
            ref mut held,
            ..
        } = cmd.kind
            && levels == next
            && until > now + RENEW_BEFORE
            && end > until
        {
            *held = true;
            return true;
        }
        false
    }
}

impl Command {
    // Recheck even after the speaker stops, a busy write or another command
    // arriving. A held renewal must not restart its full original duration.
    pub(super) fn refresh_rumble(&mut self, now: Instant) -> bool {
        let CommandKind::Rumble {
            expires: Some(end),
            held,
            ..
        } = self.kind
        else {
            return true;
        };
        if now >= end {
            return false;
        }
        if held && let Outbound::Live { data, .. } = &mut self.frame {
            let tick = Duration::from_millis(RUMBLE_TICK_MS);
            let remaining = (end - now).as_nanos().div_ceil(tick.as_nanos());
            data[10] = remaining.min(u128::from(data[10])) as u8;
        }
        true
    }
}

impl Peer {
    pub(in crate::session::wifi) fn share_rumble(&mut self, enabled: bool) {
        if enabled {
            let rumble = self.shared_rumble.get_or_insert_default();
            // A later removal can be for an unrelated command. Remember
            // the running levels independently of the direct entry.
            if self.route.installed || !self.route.enabled {
                rumble.sent = None;
            }
        } else {
            self.shared_rumble = None;
        }
    }

    // While data displaces a direct station, every-wake replies would go
    // out over the slow path. Never apply this to an unrelated removal.
    pub(in crate::session::wifi) fn motor_handoff(&self, now: Instant) -> Option<Instant> {
        let sent = self.shared_rumble.as_ref()?.sent?;
        (self.route.shared_stereo
            && self.route.enabled
            && !self.route.installed
            && !self.route.blocked
            && !self.route.failed
            && !self.setup_contention
            && now.saturating_duration_since(sent) < STREAM_HOLDOFF)
            .then_some(sent)
    }

    pub(super) fn yield_after_motor(&self, now: Instant) -> bool {
        self.motor_handoff(now).is_some_and(|sent| {
            now.saturating_duration_since(self.last_empty.unwrap_or(sent).max(sent))
                < EMPTY_INTERVAL
        })
    }
}
