// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Drive the guided checks with encrypted Series traffic on one association.
use super::*;
use diagnose::tests::{Goal, Grade};

fn series_at_rest(s: &mut Session<Wifi<Recording>>) -> io::Result<()> {
    let id = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    let identify = gip::packet(4, SYSTEM, 2, &metadata::series_example((5, 9), true));
    begin_discovery_for(s, 1, FIRST, 9, 2, &id, &identify)?;
    drain(s, 1)?;
    for (pn, msg) in [
        (1, capabilities_reply()),
        (2, gip::packet(3, SYSTEM, 3, &[0x80, 0, 0, 0])),
        (3, gip::packet(0x20, 0, 1, &[0; 44])),
    ] {
        s.wifi_packet(&mut encrypted(FIRST, 9, pn, &msg), Instant::now())?;
        drain(s, 1)?;
    }
    s.expire_wifi(Instant::now())?;
    Ok(())
}

#[test]
fn guided_input_requires_movement_rest_and_a_fresh_return() -> io::Result<()> {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Pattern {
        Burst,
        Gap,
        Short,
        Held,
        NoRest,
        NoReturn,
        NoRelease,
        Complete,
    }
    use Pattern::*;
    for goal in [Goal::Saved, Goal::Reconnect] {
        for pattern in [
            Burst, Gap, Short, Held, NoRest, NoReturn, NoRelease, Complete,
        ] {
            let events = diagnose::tests::events(|| {
                let mut radio = Wifi::new(AP, vec![44], Recording::default());
                radio.diagnostic = true;
                let mut s =
                    Session::new(&mut radio, false, Instant::now(), Bonds::fixture([FIRST]));
                step(Step::Beacon);
                series_at_rest(&mut s)?;
                let start = Instant::now();
                let mut advance = diagnose::tests::progress(start, goal);
                assert!(!advance(&mut s, start));
                for tick in 1..=600 {
                    let at = start + Duration::from_millis(100 * tick);
                    let moving = if tick % 2 == 0 { 80 } else { 176 };
                    let value = match pattern {
                        Burst if tick == 1 => Some(moving),
                        Burst if tick == 2 => Some(0),
                        Burst => None,
                        Gap => (tick % 80 < 60).then_some(moving),
                        Short | NoRest => Some(moving),
                        Held => Some(80),
                        _ if tick <= 121 => Some(moving),
                        _ if tick == 122 => Some(0),
                        NoReturn => None,
                        _ if tick <= 242 => None,
                        NoRelease => Some(moving),
                        _ if tick <= 283 => Some(moving),
                        _ => Some(0),
                    };
                    let mut frame = if let Some(x) = value {
                        let mut data = [0; 44];
                        data[7] = x;
                        // Shorter than the controls, Share map and timestamp combined.
                        let len = if pattern == Short { 39 } else { 44 };
                        let input = gip::packet(0x20, 0, (tick % 255 + 1) as u8, &data[..len]);
                        encrypted(FIRST, 9, tick + 3, &input)
                    } else {
                        packet(FIRST, 0x11c8, &[1, 0])
                    };
                    s.wifi_packet(&mut frame, at)?;
                    s.expire_wifi(at)?;
                    if advance(&mut s, at) {
                        assert!(tick >= 200);
                        assert!(s.clients.0[&1].input_ready());
                        let mismatch = s.clients.0[&1].wireless(at).input_size_mismatch;
                        if pattern == Short {
                            let size = mismatch.unwrap();
                            assert_eq!(
                                (size.count, size.received, size.advertised),
                                (tick, 39, 44)
                            );
                        } else {
                            assert!(mismatch.is_none());
                        }
                        return Ok(());
                    }
                }
                panic!("unbounded input check: {pattern:?}")
            })?;
            let r = diagnose::tests::input_result(goal, &events);
            let errors = events
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        Evidence::InputSize {
                            advertised: 44,
                            received: 39
                        }
                    )
                })
                .count();
            assert_eq!(errors, usize::from(pattern == Short));
            assert_eq!(r.associations, 1);
            assert!(r.checks.contains(&(Step::Input, Grade::Pass)));
            if pattern == Short {
                assert_eq!(r.reports, 1);
            }
            if pattern == Burst {
                assert_eq!(r.reports, 3);
            }
            let missing = match pattern {
                Short | Held | Burst | Gap => Step::Motion,
                NoRest => Step::Idle,
                NoReturn | NoRelease => Step::Resume,
                Complete => {
                    assert_eq!(r.grade, Grade::Pass);
                    assert!(r.checks.contains(&(Step::Resume, Grade::Pass)));
                    continue;
                }
            };
            assert_eq!(r.grade, Grade::Inconclusive, "{goal:?} {pattern:?}");
            assert!(r.checks.contains(&(missing, Grade::Inconclusive)));
        }
    }
    Ok(())
}
