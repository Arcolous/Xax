// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Reproduce the change from idle polling to movement using each
//! production delivery policy and a simulated radio clock.
use super::*;
use crate::status::{ReplyTiming, Timings};

fn after_rest(policy: RadioPolicy, cycle: u32, completion: u32) -> io::Result<Wifi<Recording>> {
    let mut radio = Wifi::new(
        AP,
        vec![161],
        Recording {
            policy,
            ..Recording::default()
        },
    );
    radio.associate(1, FIRST)?;
    let p = radio.peers.get_mut(&1).unwrap();
    p.setup = false;
    p.update_recovery(1, p.last_seen, policy.wake_recovery);
    if p.learning {
        let us = |t: u32| Duration::from_micros(t.into());
        for seq in 1..=12 {
            let prev = p.last_seen;
            p.last_seen += us(cycle);
            p.recovery.wake(us(cycle));
            p.recovery.sent(seq, p.last_seen);
            p.recovery
                .status(seq, completion != 0, p.last_seen + us(completion));
            p.observe_input(1, p.last_seen, prev, seq as u8);
        }
        p.restore_timings(
            1,
            Timings {
                active: Some(ReplyTiming {
                    report_us: cycle,
                    interval_us: cycle,
                    delay_us: cycle * 3 / 8,
                }),
                idle: None,
            },
        );
        for _ in 0..9 {
            p.respond(&radio.io, p.last_seen + us(cycle * 8), false, false)?;
        }
    }
    radio.io.frames.borrow_mut().clear();
    Ok(radio)
}

#[test]
fn fast_return_uses_this_cards_clock_only_after_consistently_late_completions() -> io::Result<()> {
    let us = Duration::from_micros;
    let qualcomm = hardware::Device {
        driver: Some("ath11k_pci".into()),
        ..Default::default()
    };
    for policy in [
        mt7922_card().card_policy(FULL_TX),
        intel_43f0().card_policy(FULL_TX),
        intel_card().card_policy(TxCapabilities::default()),
        qualcomm.card_policy(FULL_TX),
        RadioPolicy::CARD,
    ] {
        for cycle in [4_000, 8_000, 12_000] {
            for completion in [0, cycle / 4, cycle * 3 / 4] {
                let mut radio = after_rest(policy, cycle, completion)?;
                let at = radio.peers[&1].last_seen + us(u64::from(cycle) * 8);
                radio.received(1, at, &gip::packet(0x20, 0, 13, &[0; 14]))?;
                let p = radio.peers.get_mut(&1).unwrap();
                let shifted = completion > cycle / 2;
                assert_eq!(radio.io.frames.borrow().len(), usize::from(!shifted));
                let active = us(u64::from(cycle * 3 / 8));
                let idle = us(u64::from(cycle * 8 - cycle * 5 / 8));
                assert_eq!(
                    p.wake_timeout(&radio.io, at, idle)?,
                    if shifted { active } else { idle }
                );
                p.wake_timeout(&radio.io, at + active, idle)?;
                assert_eq!(radio.io.frames.borrow().len(), 1);
                p.wake_timeout(&radio.io, at + idle, idle)?;
                p.wake_timeout(&radio.io, at + idle + us(10), idle)?;
                assert_eq!(radio.io.frames.borrow().len(), 2);
                assert_eq!(p.last_seen, at);
            }
        }
    }
    Ok(())
}

#[test]
fn driver_delivery_and_receivers_never_arm_return_timers() -> io::Result<()> {
    for policy in [
        intel_card().card_policy(FULL_TX),
        receiver("02e6").receiver_defaults(),
        receiver("02fe").receiver_defaults(),
    ] {
        let mut radio = after_rest(policy, 8000, 5600)?;
        let ms = Duration::from_millis;
        let at = radio.peers[&1].last_seen + ms(65);
        radio.received(1, at, &gip::packet(0x20, 0, 13, &[0; 14]))?;
        let p = radio.peers.get_mut(&1).unwrap();
        assert!(!p.learning);
        assert_eq!(p.wake_timeout(&radio.io, at, ms(100))?, ms(100));
        assert_eq!(
            radio.io.frames.borrow().len(),
            usize::from(policy.delivery == ControllerDelivery::HostManaged)
        );
    }
    Ok(())
}

#[test]
fn inconsistent_completion_times_and_non_input_frames_keep_the_immediate_reply() -> io::Result<()> {
    let ms = Duration::from_millis;
    for (noisy, packet) in [
        (true, gip::packet(0x20, 0, 13, &[0; 14])),
        (false, gip::packet(0x20, 1, 13, &[0; 14])),
        (false, gip::packet(0x20, 0, 0, &[0; 14])),
        (false, gip::packet(3, SYSTEM, 13, &[0x80, 0, 0, 0])),
        (false, vec![0x20, 0, 13, 14]),
        (false, Vec::new()),
    ] {
        let mut radio = after_rest(RadioPolicy::CARD, 8000, 5600)?;
        let p = radio.peers.get_mut(&1).unwrap();
        if noisy {
            // Median remains late, but the completions no longer cluster.
            for (seq, delay) in [1, 6, 2, 6, 1, 6, 2, 6, 6].into_iter().enumerate() {
                let sent = p.last_seen + ms(seq as u64 * 6);
                p.recovery.sent(seq as u16, sent);
                p.recovery.status(seq as u16, true, sent + ms(delay));
            }
        }
        let at = p.last_seen + ms(64);
        radio.received(1, at, &packet)?;
        assert_eq!(radio.io.frames.borrow().len(), 1);
        let p = radio.peers.get_mut(&1).unwrap();
        assert_eq!(p.wake_timeout(&radio.io, at, ms(70))?, ms(59));
    }
    Ok(())
}

#[test]
fn early_reply_does_not_train_idle_or_keep_stale_deadlines() -> io::Result<()> {
    let ms = Duration::from_millis;
    for slow_sent in [false, true] {
        let mut radio = after_rest(RadioPolicy::CARD, 8000, 5600)?;
        let mut at = radio.peers[&1].last_seen;
        let mut send = |radio: &mut Wifi<Recording>, gap, seq| -> io::Result<()> {
            let previous = at;
            at += ms(gap);
            radio.received(1, at, &gip::packet(0x20, 0, seq, &[0; 14]))?;
            radio
                .peers
                .get_mut(&1)
                .unwrap()
                .observe_input(1, at, previous, seq);
            Ok(())
        };
        send(&mut radio, 64, 13)?;
        let p = radio.peers.get_mut(&1).unwrap();
        let start = p.last_seen;
        assert_eq!(p.wake_timeout(&radio.io, start, ms(70))?, ms(3));
        assert_eq!(p.wake_timeout(&radio.io, start + ms(3), ms(70))?, ms(56));
        if slow_sent {
            p.wake_timeout(&radio.io, start + ms(59), ms(70))?;
            send(&mut radio, 64, 21)?;
        }
        for seq in 22..=34 {
            send(&mut radio, 8, seq)?;
            let p = radio.peers.get_mut(&1).unwrap();
            p.wake_timeout(&radio.io, p.last_seen + ms(3), ms(70))?;
        }
        let p = radio.peers.get_mut(&1).unwrap();
        assert_eq!(
            p.recovery.timings().idle.map(|t| t.delay_us),
            slow_sent.then_some(59000)
        );
        let count = radio.io.frames.borrow().len();
        p.wake_timeout(&radio.io, p.last_seen + ms(59), ms(70))?;
        assert_eq!(radio.io.frames.borrow().len(), count);
    }
    Ok(())
}

#[test]
fn both_deadlines_yield_to_commands_and_real_wakes() -> io::Result<()> {
    let ms = Duration::from_millis;
    for before in [true, false] {
        let mut radio = after_rest(RadioPolicy::CARD, 8000, 5600)?;
        let p = radio.peers.get_mut(&1).unwrap();
        let start = p.last_seen + ms(64);
        let queue = |p: &Peer| p.queue(AP, false, &[5, SYSTEM, 7, 1, 1]);
        if before {
            queue(p)?;
        }
        radio.received(1, start, &gip::packet(0x20, 0, 13, &[0; 14]))?;
        let p = radio.peers.get_mut(&1).unwrap();
        if !before {
            queue(p)?;
        }
        p.wake_timeout(&radio.io, start + ms(3), ms(70))?;
        assert_eq!(radio.io.frames.borrow().len(), usize::from(before));
        if !before {
            p.wake_timeout(&radio.io, start + ms(59), ms(70))?;
            assert!(radio.io.frames.borrow().is_empty());
            p.respond(&radio.io, start + ms(64), false, false)?;
        }
        assert_eq!(radio.io.frames.borrow()[0][0], 0x88);
        assert!(p.pending.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn a_missed_fast_window_does_not_spend_the_slow_reply_on_a_short_clock() -> io::Result<()> {
    let mut radio = after_rest(RadioPolicy::CARD, 4000, 3000)?;
    let ms = Duration::from_millis;
    let at = radio.peers[&1].last_seen + ms(32);
    radio.received(1, at, &gip::packet(0x20, 0, 13, &[0; 14]))?;
    let p = radio.peers.get_mut(&1).unwrap();
    assert_eq!(
        p.wake_timeout(&radio.io, at + ms(4), ms(40))?,
        Duration::from_micros(25500)
    );
    assert!(radio.io.frames.borrow().is_empty());
    p.wake_timeout(&radio.io, at + ms(30), ms(40))?;
    assert_eq!(radio.io.frames.borrow().len(), 1);
    Ok(())
}

#[test]
fn quiet_polls_stay_immediate_and_the_first_fast_input_keeps_both_deadlines() -> io::Result<()> {
    let ms = Duration::from_millis;
    for (saved, sent, gap) in [
        (true, true, 64),
        (false, true, 64),
        (true, false, 64),
        (true, true, 128),
    ] {
        let mut radio = after_rest(RadioPolicy::CARD, 8000, 6000)?;
        let p = radio.peers.get_mut(&1).unwrap();
        if saved {
            let mut timings = p.recovery.timings();
            timings.idle = Some(ReplyTiming {
                report_us: 8000,
                interval_us: 64000,
                delay_us: 59000,
            });
            p.restore_timings(1, timings);
        }
        let previous = p.last_seen + ms(64);
        p.respond(&radio.io, previous, false, false)?;
        if sent {
            p.wake_timeout(&radio.io, previous + ms(59), ms(70))?;
        }
        radio.io.frames.borrow_mut().clear();
        let poll = previous + ms(gap);
        p.respond(&radio.io, poll, false, false)?;
        assert_eq!(radio.io.frames.borrow().len(), 1);
        p.wake_timeout(&radio.io, poll + ms(3), ms(70))?;
        assert_eq!(radio.io.frames.borrow().len(), 1);
        let at = poll + ms(8);
        radio.received(1, at, &gip::packet(0x20, 0, 13, &[0; 14]))?;
        let p = radio.peers.get_mut(&1).unwrap();
        p.observe_input(1, at, poll, 13);
        assert_eq!(p.wake_timeout(&radio.io, at, ms(70))?, ms(3));
        assert_eq!(p.wake_timeout(&radio.io, at + ms(3), ms(70))?, ms(56));
        assert_eq!(radio.io.frames.borrow().len(), 2);
        p.wake_timeout(&radio.io, poll + ms(59), ms(70))?;
        assert_eq!(radio.io.frames.borrow().len(), 2);
        p.wake_timeout(&radio.io, at + ms(59), ms(70))?;
        assert_eq!(radio.io.frames.borrow().len(), 3);
    }
    Ok(())
}
