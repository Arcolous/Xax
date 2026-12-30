// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Optional contention adjustment on the temporary Xbox group owner.
//! This changes neither the PCM queue nor the station's Wi-Fi priority.
use crate::status::AudioDelivery;
use std::io;

#[derive(Clone, Copy)]
struct Sample {
    skipped: u64,
    timely: u64,
}

impl Sample {
    // Count each period once, including local skips. A late or absent
    // report is not proof of loss, but cannot qualify as timely delivery.
    fn between(start: AudioDelivery, end: AudioDelivery, minimum: u64) -> Option<Self> {
        let skipped = end.dropped().checked_sub(start.dropped())?;
        let periods = end.submitted.checked_sub(start.submitted)? + skipped;
        if periods < minimum {
            return None;
        }
        Some(Self {
            skipped: skipped * 1000 / periods,
            timely: end.stereo_acked.checked_sub(start.stereo_acked)? * 1000 / periods,
        })
    }

    // Rates per thousand periods. On lighter links even 4–7% skips
    // got worse with the wider window. Require both substantial cuts
    // and a deficit of timely ACKs, with enough feedback to compare.
    fn congested(self) -> bool {
        self.skipped >= 100 && self.timely >= 500 && self.skipped + self.timely <= 960
    }
}

#[derive(Default)]
enum Mode {
    #[default]
    Normal,
    Trying(Sample),
    Balanced,
    // Do not repeatedly disturb the link if the change did not help.
    Reverted,
    // Do not retry a rejected command on this interface.
    Unsupported,
}

#[derive(Default)]
pub(super) struct Queue {
    mode: Mode,
    start: Option<AudioDelivery>,
}

impl Queue {
    pub(super) fn balanced(&self) -> bool {
        matches!(self.mode, Mode::Trying(_) | Mode::Balanced)
    }

    pub(super) fn update(
        &mut self,
        audio: Option<AudioDelivery>,
        mut apply: impl FnMut(bool) -> io::Result<()>,
    ) {
        if matches!(self.mode, Mode::Unsupported) {
            return;
        }
        // Never compare different streams or try to fix a frame-size refusal.
        let Some(audio) = audio.filter(|end| {
            self.start.is_none_or(|start| {
                end.oversized == start.oversized
                    && end.submitted >= start.submitted
                    && end.dropped() >= start.dropped()
                    && end.stereo_acked >= start.stereo_acked
            })
        }) else {
            self.start = None;
            if self.balanced() {
                self.restore(&mut apply, Mode::Normal);
            } else {
                self.mode = Mode::Normal;
            }
            return;
        };
        if matches!(self.mode, Mode::Reverted) {
            return;
        }
        let start = self.start.get_or_insert(audio);
        let normal = matches!(self.mode, Mode::Normal);
        // Approximately two seconds to qualify, four to judge the result.
        let Some(sample) = Sample::between(*start, audio, if normal { 250 } else { 500 }) else {
            return;
        };
        *start = audio;
        match self.mode {
            Mode::Normal if sample.congested() => {
                if let Err(error) = apply(true) {
                    // An immediate netlink error can also mean a lost ACK.
                    eprintln!("Could not adjust Xbox voice queue: {error}");
                    self.restore(&mut apply, Mode::Unsupported);
                } else {
                    self.mode = Mode::Trying(sample);
                }
            }
            Mode::Trying(before) => {
                // Allow for periods in flight across the sample boundary.
                // A reduction in skips must not hide slower delivery.
                if sample.skipped <= before.skipped + 20
                    && sample.timely + 20 >= before.timely
                    && (sample.skipped < before.skipped || sample.timely > before.timely)
                {
                    self.mode = Mode::Balanced;
                } else {
                    self.restore(&mut apply, Mode::Reverted);
                }
            }
            Mode::Balanced if sample.timely < 500 => self.restore(&mut apply, Mode::Reverted),
            _ => {}
        }
    }

    fn restore(&mut self, apply: &mut impl FnMut(bool) -> io::Result<()>, next: Mode) {
        self.mode = match apply(false) {
            Ok(()) => next,
            Err(error) => {
                eprintln!("Could not restore Xbox voice queue: {error}");
                Mode::Unsupported
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(periods: u64, dropped: u64, acked: u64) -> Option<AudioDelivery> {
        Some(AudioDelivery {
            submitted: periods - dropped,
            expired: dropped,
            stereo_acked: acked,
            ..Default::default()
        })
    }

    fn unchanged(q: &mut Queue, audio: Option<AudioDelivery>) {
        q.update(audio, |_| panic!("unexpected queue change"));
    }

    fn change(q: &mut Queue, audio: Option<AudioDelivery>, expected: bool) {
        let mut calls = vec![];
        q.update(audio, |balanced| {
            calls.push(balanced);
            Ok(())
        });
        assert_eq!(calls, [expected]);
    }

    #[test]
    fn lighter_shared_links_and_timely_drivers_keep_their_normal_queue() {
        for (skipped, timely) in [(10, 236), (14, 226), (17, 220), (24, 185), (50, 199)] {
            let mut q = Queue::default();
            unchanged(&mut q, counts(0, 0, 0));
            unchanged(&mut q, counts(250, skipped, timely));
        }
        let mut q = Queue::default();
        unchanged(&mut q, counts(0, 0, 0));
        change(&mut q, counts(250, 71, 155), true);
        change(&mut q, counts(0, 0, 0), false);
        let mut oversized = counts(250, 71, 155).unwrap();
        oversized.oversized = 1;
        unchanged(&mut q, counts(0, 0, 0));
        unchanged(&mut q, Some(oversized));
    }

    #[test]
    fn starts_only_with_repeated_skips_and_confirmed_delivery_on_this_stream() {
        let mut q = Queue::default();
        unchanged(&mut q, counts(0, 0, 0));
        unchanged(&mut q, counts(250, 0, 250));
        unchanged(&mut q, counts(500, 5, 490));
        unchanged(&mut q, counts(750, 60, 490));
        unchanged(&mut q, counts(999, 100, 670));
        unchanged(&mut q, None);
        unchanged(&mut q, counts(999, 100, 670));
        change(&mut q, counts(1249, 140, 850), true);
        change(&mut q, None, false);
        unchanged(&mut q, None);
    }

    #[test]
    fn keeps_improvement_until_playback_ends_or_feedback_stalls() {
        for stop in [true, false] {
            let mut q = Queue::default();
            unchanged(&mut q, counts(0, 0, 0));
            change(&mut q, counts(250, 50, 176), true);
            unchanged(&mut q, counts(750, 100, 616));
            unchanged(&mut q, counts(1250, 105, 1106));
            change(
                &mut q,
                if stop { None } else { counts(1750, 120, 1106) },
                false,
            );
            unchanged(&mut q, None);
        }
    }

    #[test]
    fn reverts_worse_skips_or_fewer_timely_reports_without_oscillating() {
        for (drops, timely) in [(130, 370), (20, 300), (100, 350)] {
            let mut q = Queue::default();
            unchanged(&mut q, counts(0, 0, 0));
            change(&mut q, counts(250, 50, 175), true);
            change(&mut q, counts(750, 50 + drops, 175 + timely), false);
            unchanged(&mut q, counts(1000, 100 + drops, 350 + timely));
            unchanged(&mut q, None);
        }
    }

    #[test]
    fn a_lost_ack_reasserts_defaults_and_disables_adjustments_for_the_interface() {
        for fail_restore in [true, false] {
            let mut q = Queue::default();
            unchanged(&mut q, counts(0, 0, 0));
            let mut calls = vec![];
            q.update(counts(250, 50, 175), |on| {
                calls.push(on);
                if on || fail_restore {
                    Err(io::ErrorKind::TimedOut.into())
                } else {
                    Ok(())
                }
            });
            assert_eq!(calls, [true, false]);
            unchanged(&mut q, None);
            unchanged(&mut q, counts(0, 0, 0));
            unchanged(&mut q, counts(250, 50, 175));
        }
    }
}
