// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One-shot hardware check. All four motor enable bits are set on every write,
//! so a zero magnitude actively silences that motor, including both grips.
use crate::gamepad::stop_rumble;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
enum Step {
    Silence,
    Left,
    Gap,
    Right,
    Finish,
}

pub(crate) struct TriggerTest {
    armed: bool,
    deadline: Option<Instant>,
    active: Option<(u8, Step, Instant)>,
}
impl TriggerTest {
    pub fn new(armed: bool) -> Self {
        Self {
            armed,
            deadline: None,
            active: None,
        }
    }
    pub fn arm(&mut self, now: Instant) -> std::io::Result<String> {
        if self.active.is_some() || self.waiting(now) {
            return Err(std::io::Error::other(
                "trigger test already armed or running",
            ));
        }
        // An unattended service must not take over rumble hours after a
        // forgotten request. The foreground hardware test has no deadline.
        self.armed = true;
        self.deadline = Some(now + Duration::from_secs(30));
        Ok("Tap A on a rumble-enabled gamepad within 30 seconds to test the left and right triggers.".into())
    }
    fn waiting(&self, now: Instant) -> bool {
        self.armed && self.deadline.is_none_or(|until| now < until)
    }
    pub fn select(&mut self, id: u8, name: &str, report: &[u8], big_endian: bool, now: Instant) {
        if self.waiting(now) && report.len() >= 14 && report[usize::from(big_endian)] & 0x10 != 0 {
            self.armed = false;
            self.active = Some((id, Step::Silence, now));
            println!(
                "{}: selected for trigger test",
                crate::device_name::label(id, 0, name)
            );
        }
    }
    pub fn owns(&self, id: u8) -> bool {
        self.active.is_some_and(|(target, _, _)| target == id)
    }
    pub fn cancel(&mut self, id: u8, name: &str, reason: &str) {
        if self.owns(id) {
            self.active = None;
            println!(
                "{}: trigger test cancelled ({reason})",
                crate::device_name::label(id, 0, name)
            );
        }
    }
    pub fn next(&mut self, id: u8, now: Instant) -> Option<(&'static str, [u8; 9])> {
        let (target, step, due) = self.active?;
        if id != target || now < due {
            return None;
        }
        // GIP rumble fields: reserved, mask, LT, RT, left grip, right grip,
        // duration (10 ms), delay (10 ms), additional repetitions.
        let (label, packet, next) = match step {
            Step::Silence => ("all motors off", stop_rumble(), Some((Step::Left, 250))),
            Step::Left => (
                "left trigger only",
                [0, 15, 65, 0, 0, 0, 120, 0, 0],
                Some((Step::Gap, 1200)),
            ),
            Step::Gap => (
                "four-second pause",
                stop_rumble(),
                Some((Step::Right, 4000)),
            ),
            Step::Right => (
                "right trigger only",
                [0, 15, 0, 65, 0, 0, 120, 0, 0],
                Some((Step::Finish, 1200)),
            ),
            Step::Finish => ("complete; all motors off", stop_rumble(), None),
        };
        self.active = next.map(|(s, ms)| (id, s, now + Duration::from_millis(ms)));
        Some((label, packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn service_trigger_request_expires_and_cannot_replace_active_pulses() {
        let mut test = TriggerTest::new(false);
        let start = Instant::now();
        let mut report = [0; 14];
        report[0] = 0x10;
        test.arm(start).unwrap();
        assert!(test.arm(start).is_err());
        let later = start + Duration::from_secs(30);
        test.select(1, "Pad", &report, false, later);
        assert!(!test.owns(1));
        test.arm(later).unwrap();
        test.select(2, "Pad", &report, false, later);
        assert!(test.arm(later).is_err());
        assert!(test.owns(2));
        test.cancel(2, "Pad", "disconnected");
        test.arm(later).unwrap();
    }

    #[test]
    fn isolated_pulses_and_stop() {
        let t = Instant::now();
        let mut test = TriggerTest::new(true);
        let mut report = [0; 14];
        report[0] = 0x10;
        test.select(2, "Big-endian gamepad", &report, true, t);
        assert!(!test.owns(2)); // Left bumper uses the same bit in the other byte.
        report.swap(0, 1);
        test.select(1, "Big-endian gamepad", &report, true, t);
        report.swap(0, 1);
        test.select(2, "Gamepad", &report, false, t);
        let at = |ms| t + Duration::from_millis(ms);
        assert!(test.next(2, t).is_none());
        for (ms, expected) in [
            (0, stop_rumble()),
            (250, [0, 15, 65, 0, 0, 0, 120, 0, 0]),
            (1450, stop_rumble()),
            (5450, [0, 15, 0, 65, 0, 0, 120, 0, 0]),
            (6650, stop_rumble()),
        ] {
            if ms > 0 {
                assert!(test.next(1, at(ms - 1)).is_none())
            }
            assert_eq!(test.next(1, at(ms)).unwrap().1, expected);
        }
        test.select(1, "Gamepad", &report, false, at(7000));
        assert!(!test.owns(1));
    }
}
