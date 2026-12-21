pub(in crate::session::wifi) use super::enrollment::Finding;
use super::{evidence::*, *};
use interface::fixture::simulated;
use std::fs;

fn config() -> Config {
    Config {
        shared: false,
        go: false,
        channel: 36,
        up: true,
        driver_rate: false,
        driver_uapsd: false,
        monitor_first: false,
        monitor_retry: true,
        temporary_station: true,
        prepare_first_pairing: false,
    }
}

fn submission(path: &Path) -> io::Result<Log> {
    submission_for(path, simulated())
}

fn submission_for(path: &Path, fixture: interface::fixture::Fixture) -> io::Result<Log> {
    let mut log = Log::create(path)?;
    log.add(Evidence::Card {
        selected: fixture.selection(),
        fixture: Box::new(fixture),
    })?;
    Ok(log)
}

// The actual synthetic controller exercises both saved and newly paired paths.
// Call this only after the simulation verified a fresh Linux input report.
pub(in crate::session::wifi) fn sample<T: Air>(session: &mut Session<Wifi<T>>, reconnect: bool) {
    let goal = if reconnect {
        Goal::Reconnect
    } else {
        Goal::Pair
    };
    let now = Instant::now();
    let mut progress = trial::Progress::new(goal, now);
    assert_eq!(progress.observe(session, now, &mut true), None);
    assert_eq!(
        progress.observe(session, now + Duration::from_secs(13), &mut true),
        Some(End::Done)
    );
}

#[derive(PartialEq)]
pub(in crate::session::wifi) enum Scenario {
    Generic,
    IntelFirstReply,
    IntelRecovery,
}

pub(in crate::session::wifi) fn enrollment(
    scenario: Scenario,
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let intel = scenario != Scenario::Generic;
    let resync = scenario == Scenario::IntelRecovery;
    let first = scenario == Scenario::IntelFirstReply;
    let dir = nix::unistd::mkdtemp("/tmp/xax-guided-XXXXXX")?;
    let path = dir.join("one.jsonl");
    let mut fixture = simulated();
    let channel = if intel {
        fixture.report["hardware"] =
            serde_json::json!({"bus":"pci","vendor":"8086","product":"43f0"});
        161
    } else {
        fixture.report["driver"] = "test".into();
        36
    };
    let caps = fixture.selection();
    let mut log = submission_for(&path, fixture)?;
    log.add(Evidence::Profile { empty: !first })?;
    let mut events = Vec::new();
    {
        let _capture = Capture::start();
        run()?;
        Capture::drain(|_, e| {
            events.push(e);
            Ok(())
        })?;
    }
    let mut events = events.into_iter();
    for goal in [Goal::Pair, Goal::Reconnect] {
        let config =
            Config::select(caps, goal, Variant::Baseline, false, false, channel, true).unwrap();
        assert_eq!(config.prepare_first_pairing, intel && goal == Goal::Pair);
        log.begin(goal, Variant::Baseline)?;
        log.add(Evidence::Plan { config })?;
        log.add(Evidence::Step { step: Step::Beacon })?;
        let mut samples = 0;
        for event in events.by_ref() {
            if matches!(event, Evidence::Sample { .. }) {
                samples += 1;
            }
            log.add(event)?;
            if samples == 2 {
                break;
            }
        }
        let a = log.end(End::Done)?;
        assert_eq!(a.grade(End::Done), Grade::Pass, "{goal:?} {:?}", a.seen);
        assert!(a.installed && a.hello && a.first.is_some());
        assert_eq!(a.request, goal == Goal::Pair);
        if goal == Goal::Pair {
            assert!(a.ack > 0);
            assert_eq!(a.negative > 0, !first);
            let pairing = a.result(0, End::Done).pairing.unwrap();
            assert_eq!(pairing.finding, Finding::Verified);
            assert!(a.enrollment.new_to_profile() && !a.enrollment.previously_saved());
            assert_eq!(a.enrollment.station_attempted_at_sync, intel);
            assert_eq!(
                a.enrollment.first_route,
                Some(if intel {
                    Route::TemporaryStation
                } else {
                    Route::Ap
                })
            );
            if first {
                assert_eq!(
                    (pairing.requests, pairing.submitted, pairing.acknowledged),
                    (1, 1, 1)
                );
                assert!(!pairing.restart_requested);
            } else if resync {
                assert_eq!(a.associations, 2);
                assert_eq!(
                    (pairing.requests, pairing.submitted, pairing.negative),
                    (2, 3, 2)
                );
            }
            assert!(pairing.saved && pairing.first_reply_us.is_some());
        }
    }
    log.finish(false)?;
    drop(log);
    replay(&path, false)?;
    let body = fs::read_to_string(&path)?;
    for forbidden_pattern in [
        "7e0203040506",
        "126,2,3,4,5,6",
        "7e0605040302",
        "126,6,5,4,3,2",
        "private",
        "secret",
        "cookie",
        "fingerprint",
        "payload",
        "certificate",
        "0x62",
        "xax-wifi-",
    ] {
        assert!(!body.contains(forbidden_pattern), "{forbidden_pattern}");
    }
    assert_eq!(body.contains(r#""event":"resync""#), resync);
    if resync {
        assert_eq!(body.matches("station_prepared").count(), 2);
        assert_eq!(body.matches(r#""state":"restart_requested""#).count(), 1);
        assert_eq!(body.matches(r#""state":"resync_requested""#).count(), 1);
    }
    if intel {
        assert!(
            body.find("station_prepared").unwrap() < body.find(r#""event":"submitted""#).unwrap()
        );
    }
    assert!(body.contains("protected_metadata"));
    assert!(body.contains("association_to_input_ms"));
    assert_eq!(fs::read_dir(&dir)?.count(), 1);
    fs::remove_dir_all(dir)
}

pub(in crate::session::wifi) fn first_pair_failure(
    expected: Finding,
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-first-sync-XXXXXX")?;
    let path = dir.join("single.jsonl");
    let mut log = submission(&path)?;
    log.add(Evidence::Profile { empty: true })?;
    log.begin(Goal::Pair, Variant::Baseline)?;
    log.add(Evidence::Plan { config: config() })?;
    log.add(Evidence::Step { step: Step::Beacon })?;
    let a = {
        let _capture = Capture::start();
        run()?;
        log.end(End::Timeout)?
    };
    let result = a.result(0, End::Timeout);
    assert_eq!(result.pairing.unwrap().finding, expected);
    assert_ne!(result.grade, Grade::Pass);
    log.finish(false)?;
    drop(log);
    replay(&path, false)?;
    let body = fs::read_to_string(&path)?;
    assert!(!body.contains("7e0203040506") && !body.contains("126,2,3,4,5,6"));
    if expected == Finding::NoReplySubmitted {
        assert!(body.contains("send_error"));
    }
    fs::remove_dir_all(dir)
}

#[test]
fn test_comparisons_follow_evidence_and_stop_on_stalls() {
    use Variant::*;
    let mut caps = simulated().selection();
    caps.driver_uapsd = false;
    caps.driver_rate = false;
    let mut a = Assessment::new(Goal::Pair, Baseline, 0);
    let mut plan = config();
    plan.shared = true;
    a.observe(10, &Evidence::Plan { config: plan });
    a.observe(
        11,
        &Evidence::Step {
            step: Step::StartAp,
        },
    );
    assert_eq!(a.comparisons(End::Error, caps), [OtherRole]);
    caps.require_go = true;
    assert!(a.comparisons(End::Error, caps).is_empty());
    a.observe(12, &Evidence::Step { step: Step::Beacon });
    assert_eq!(a.grade(End::Timeout), Grade::Inconclusive);
    caps.require_go = false;
    assert_eq!(a.comparisons(End::Timeout, caps), [OtherRole]);
    caps.require_go = true;
    a.observe(
        13,
        &Evidence::Request {
            dbm: None,
            retry: false,
        },
    );
    assert_eq!(
        a.comparisons(End::Timeout, caps),
        [MonitorFirst, ApOnly, NoStation]
    );
    a.observe(
        20,
        &Evidence::Step {
            step: Step::Association,
        },
    );
    assert_eq!(a.comparisons(End::Timeout, caps), [DriverRate, DriverUapsd]);
    a.observe(21, &Evidence::Plan { config: config() });
    assert_eq!(
        a.comparisons(End::Timeout, caps),
        [StationDown, DriverRate, DriverUapsd, OtherBand]
    );
    a.observe(25, &Evidence::Step { step: Step::Hello });
    assert_eq!(
        a.comparisons(End::Timeout, caps),
        [DriverRate, DriverUapsd, OtherBand]
    );
    for cause in [End::Stalled, End::Interrupted, End::Approval, End::Changed] {
        assert!(a.comparisons(cause, caps).is_empty());
    }
    a.observe(
        26,
        &Evidence::Failure {
            reason: Reason::AuthenticationFailed,
        },
    );
    assert!(a.comparisons(End::Timeout, caps).is_empty());
}

#[test]
fn replay_keeps_unconfirmed_delivery_distinct_from_encrypted_input() {
    let mut a = Assessment::new(Goal::Pair, Variant::Baseline, 100);
    a.observe(110, &Evidence::Step { step: Step::Beacon });
    a.observe(
        120,
        &Evidence::Request {
            dbm: Some(-58),
            retry: false,
        },
    );
    a.observe(
        135,
        &Evidence::Submitted {
            route: Route::Ap,
            accepted: true,
        },
    );
    let result = a.result(1200, End::Timeout);
    assert_eq!(result.negative_reports, 0);
    assert!(
        result
            .checks
            .contains(&(Step::Transmission, Grade::Inconclusive))
    );
    a.observe(
        1210,
        &Evidence::Status {
            reply: ReplyKind::Pairing,
            ack: false,
            netlink: true,
            rate_500kbps: None,
            retries: None,
        },
    );
    assert!(
        a.result(1250, End::Timeout)
            .checks
            .contains(&(Step::Transmission, Grade::Fail))
    );
    assert_ne!(a.grade(End::Done), Grade::Pass);
    for s in [
        Step::Association,
        Step::Hello,
        Step::Metadata,
        Step::Authentication,
        Step::Encryption,
        Step::Confirmed,
        Step::ProtectedMetadata,
    ] {
        a.observe(4120, &Evidence::Step { step: s });
    }
    for state in [Milestone::Open, Milestone::Saved, Milestone::Verified] {
        a.observe(4120, &Evidence::Enrollment { state, errno: None });
    }
    a.observe(41000, &Evidence::Step { step: Step::Input });
    a.observe(
        41400,
        &Evidence::Sample {
            reports: 1,
            active: false,
            signal_dbm: None,
            max_gap_us: None,
            timing: serde_json::Value::Null,
        },
    );
    let result = a.result(42100, End::Done);
    assert_eq!(result.grade, Grade::Pass);
    assert!(result.checks.contains(&(Step::Transmission, Grade::Pass)));
    assert_eq!(result.first_input_ms, Some(40));
    assert_eq!(result.pairing_to_association_ms, Some(4));
    assert_eq!(result.association_to_input_ms, Some(36));
    a.observe(
        42000,
        &Evidence::Step {
            step: Step::Association,
        },
    );
    assert_ne!(a.grade(End::Done), Grade::Pass);
    assert!(a.first.is_none());
    assert_eq!(a.reports, 0);
}

#[test]
fn replay_compares_against_the_first_trial_of_the_same_goal() -> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-compare-XXXXXX")?;
    let path = dir.join("one");
    let mut log = submission(&path)?;
    for (goal, variant, end) in [
        (Goal::Saved, Variant::Baseline, End::Timeout),
        (Goal::Saved, Variant::StationDown, End::Ineligible),
        (Goal::Saved, Variant::DriverRate, End::Timeout),
        (Goal::Reconnect, Variant::DriverRate, End::Timeout),
    ] {
        log.begin(goal, variant)?;
        if end != End::Ineligible {
            log.add(Evidence::Step { step: Step::Beacon })?;
            log.add(Evidence::Step {
                step: Step::Association,
            })?;
            if variant == Variant::DriverRate {
                log.add(Evidence::Step { step: Step::Hello })?;
            }
        }
        log.end(end)?;
    }
    log.finish(false)?;
    drop(log);
    replay(&path, false)?;
    let mut found = Vec::new();
    for line in fs::read_to_string(&path)?.lines() {
        let record = serde_json::from_str::<Record>(line)?;
        if let Evidence::End {
            comparison: Some(diff),
            ..
        } = record.data
        {
            assert_eq!(diff.reference, 1);
            assert_eq!(
                diff.newly_passing,
                [Step::Transmission, Step::Association, Step::Hello]
            );
            assert!(diff.no_longer_passing.is_empty());
            found.push(record.attempt);
        }
    }
    assert_eq!(found, [3]);
    fs::remove_dir_all(dir)
}

#[test]
fn replay_rejects_unknown_versions_ordering_damage_and_extra_records() -> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-replay-XXXXXX")?;
    let path = dir.join("one");
    let mut log = submission(&path)?;
    log.begin(Goal::Radio, Variant::Baseline)?;
    log.add(Evidence::Step { step: Step::Beacon })?;
    log.end(End::Done)?;
    log.finish(false)?;
    drop(log);
    let bytes = fs::read_to_string(&path)?;
    for bad in [
        bytes.replacen("\"schema\":1", "\"schema\":9", 1),
        bytes.replacen("\"seq\":1", "\"seq\":3", 1),
        format!("{bytes}junk\n"),
        "{bad}\n".to_owned(),
        "x".repeat(132_000),
    ] {
        fs::write(&path, bad)?;
        assert!(replay(&path, false).is_err());
    }
    fs::write(&path, &bytes[..bytes.len() - 24])?;
    replay(&path, false)?;
    fs::remove_dir_all(dir)
}

#[test]
fn comparisons_change_only_eligible_radio_settings() {
    use Variant::*;
    let mut caps = simulated().selection();
    let choose = |caps, v| Config::select(caps, Goal::Pair, v, false, false, 36, true).unwrap();
    let stock = choose(caps, Baseline);
    let host = choose(caps, HostDelivery);
    assert_eq!(
        host,
        Config {
            driver_uapsd: false,
            ..stock
        }
    );
    let fixed = choose(caps, FixedRate);
    assert_eq!(
        fixed,
        Config {
            driver_rate: false,
            ..host
        }
    );
    assert_eq!(
        choose(caps, NoStation).pairing(),
        pairing::Support::MonitorRetry
    );
    assert_eq!(choose(caps, ApOnly).pairing(), pairing::Support::ApOnly);
    assert_eq!(
        choose(caps, MonitorFirst).pairing(),
        pairing::Support::MonitorFirst
    );
    caps.driver_uapsd = false;
    caps.driver_rate = false;
    assert_eq!(choose(caps, DriverRate), host);
    assert_eq!(choose(caps, DriverUapsd), stock);
    caps.can_test_uapsd = false;
    caps.require_go = true;
    assert!(Config::select(caps, Goal::Pair, OtherRole, true, false, 36, true).is_none());
    assert!(Config::select(caps, Goal::Pair, DriverUapsd, false, false, 36, true).is_none());
    caps.monitor_retry = [false, false];
    assert!(Config::select(caps, Goal::Pair, MonitorFirst, true, true, 36, true).is_none());
}

#[test]
fn bounded_recording_marks_dropped_observations_and_never_changes_a_later_session() -> io::Result<()>
{
    {
        let _capture = Capture::start();
        assert!(guiding());
        for _ in 0..600 {
            step(Step::Association);
        }
        let mut lost = 0;
        Capture::drain(|_, obs| {
            if let Evidence::Overflow { lost: n } = obs {
                lost = n;
            }
            Ok(())
        })?;
        assert_eq!(lost, 472);
    }
    assert!(!guiding());
    step(Step::Hello);
    Capture::drain(|_, _| panic!("a normal session must not record diagnostic events"))
}

#[test]
fn approval_and_persistence_failures_stop_radio_comparisons() -> io::Result<()> {
    for (state, expected) in [
        (Milestone::ApprovalRequired, Finding::ApprovalRequired),
        (Milestone::Denied, Finding::Denied),
        (Milestone::CredentialRejected, Finding::CredentialRejected),
        (Milestone::SaveFailed, Finding::SaveFailed),
    ] {
        let mut a = Assessment::new(Goal::Pair, Variant::Baseline, 0);
        a.observe(1, &Evidence::Plan { config: config() });
        a.observe(2, &Evidence::Step { step: Step::Beacon });
        let _capture = Capture::start();
        milestone(Milestone::Open);
        if state == Milestone::SaveFailed {
            save_failed(&io::Error::from_raw_os_error(nix::libc::ENOSPC));
        } else {
            milestone(state);
        }
        Capture::drain(|_, event| {
            if matches!(
                event,
                Evidence::Enrollment {
                    state: Milestone::SaveFailed,
                    ..
                }
            ) {
                assert_eq!(serde_json::to_value(&event)?["errno"], nix::libc::ENOSPC);
            }
            a.observe(3, &event);
            Ok(())
        })?;
        assert_eq!(a.result(4, End::Timeout).pairing.unwrap().finding, expected);
        assert!(
            a.comparisons(End::Timeout, simulated().selection())
                .is_empty()
        );
    }
    Ok(())
}

#[test]
fn wake_gap_comparison_needs_recent_activity_and_stops_after_a_carrier_change() {
    let mut a = Assessment::new(Goal::Saved, Variant::Baseline, 0);
    let caps = simulated().selection();
    a.observe(1, &Evidence::Plan { config: config() });
    a.observe(2, &Evidence::Step { step: Step::Beacon });
    for (us, active, gap) in [(3, false, 400_000), (4, true, 249_999), (5, true, 250_000)] {
        a.observe(
            us,
            &Evidence::Sample {
                reports: 12,
                active,
                signal_dbm: None,
                max_gap_us: None,
                timing: serde_json::json!({"polling":{"max_us":gap}}),
            },
        );
        assert_eq!(a.unstable, us == 5);
    }
    assert_eq!(a.comparisons(End::Done, caps), [Variant::OtherBand]);
    a.observe(
        6,
        &Evidence::Link {
            station_rx: 10,
            carrier_changes: 1,
        },
    );
    assert!(a.comparisons(End::Done, caps).is_empty());
}

#[test]
fn intel_early_station_comparison_keeps_the_same_rates_and_late_retry() {
    use Variant::*;
    let mut fixture = simulated();
    fixture.report["hardware"] = serde_json::json!({"bus":"pci","vendor":"8086","product":"43f0"});
    let caps = fixture.selection();
    let select = |v| Config::select(caps, Goal::Pair, v, true, true, 161, true).unwrap();
    let plan = select(Baseline);
    assert!(plan.prepare_first_pairing && plan.temporary_station);
    assert_eq!(
        select(DeferredStation),
        Config {
            prepare_first_pairing: false,
            ..plan
        }
    );
    for variant in [NoStation, MonitorFirst, ApOnly] {
        let alternative = select(variant);
        assert!(!alternative.prepare_first_pairing && !alternative.temporary_station);
    }
    assert!(
        Config::select(
            simulated().selection(),
            Goal::Pair,
            DeferredStation,
            true,
            true,
            161,
            true
        )
        .is_none()
    );
    for state in [Milestone::StationPrepared, Milestone::StationUnavailable] {
        let mut a = Assessment::new(Goal::Pair, Baseline, 0);
        a.observe(1, &Evidence::Plan { config: plan });
        a.observe(2, &Evidence::Step { step: Step::Beacon });
        a.observe(
            3,
            &Evidence::Request {
                dbm: None,
                retry: false,
            },
        );
        assert!(!a.comparisons(End::Timeout, caps).contains(&DeferredStation));
        a.observe(4, &Evidence::Enrollment { state, errno: None });
        let route = if state == Milestone::StationPrepared {
            Route::TemporaryStation
        } else {
            Route::Ap
        };
        a.observe(
            3050,
            &Evidence::Submitted {
                route,
                accepted: true,
            },
        );
        assert_eq!(a.enrollment.first_route, Some(route));
        assert_eq!(
            a.result(4000, End::Timeout).pairing.unwrap().first_reply_us,
            Some(3047)
        );
        assert_eq!(
            a.comparisons(End::Timeout, caps).first(),
            Some(&DeferredStation)
        );
        assert!(a.comparisons(End::Interrupted, caps).is_empty());
    }
}

#[test]
fn older_43f0_poll_trace_matches_the_new_resync_threshold_without_claiming_recovery() {
    let mut fixture = simulated();
    fixture.report["hardware"] = serde_json::json!({"bus":"pci","vendor":"8086","product":"43f0"});
    let caps = fixture.selection();
    let mut legacy = serde_json::to_value(caps).unwrap();
    legacy.as_object_mut().unwrap().remove("driver_rate");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("prepare_first_pairing");
    legacy
        .as_object_mut()
        .unwrap()
        .remove("retry_missed_pairing");
    legacy["host_on_poll_stall"] = true.into();
    legacy["driver_uapsd"] = true.into();
    let old = serde_json::from_value(legacy).unwrap();
    let mut a = Assessment::new(Goal::Pair, Variant::Baseline, 0);
    let select = |v| Config::select(caps, Goal::Pair, v, true, true, 161, true).unwrap();
    let plan = select(Variant::DriverUapsd);
    assert!(plan.driver_uapsd && plan.driver_rate && plan.prepare_first_pairing);
    let mut legacy_plan = serde_json::to_value(plan).unwrap();
    legacy_plan
        .as_object_mut()
        .unwrap()
        .remove("prepare_first_pairing");
    let plan: Config = serde_json::from_value(legacy_plan).unwrap();
    assert!(!plan.prepare_first_pairing);
    assert_eq!(
        select(Variant::Baseline),
        Config {
            driver_uapsd: false,
            prepare_first_pairing: true,
            ..plan
        }
    );
    assert_eq!(select(Variant::Baseline), select(Variant::HostDelivery));
    let mut baseline = Assessment::new(Goal::Saved, Variant::Baseline, 0);
    baseline.observe(
        1,
        &Evidence::Plan {
            config: select(Variant::Baseline),
        },
    );
    baseline.observe(2, &Evidence::Step { step: Step::Beacon });
    baseline.observe(
        3,
        &Evidence::Step {
            step: Step::Association,
        },
    );
    assert_eq!(
        baseline.comparisons(End::Timeout, caps),
        [Variant::FixedRate, Variant::DriverUapsd]
    );
    a.observe(0, &Evidence::Plan { config: plan });
    a.observe(22_296, &Evidence::Step { step: Step::Beacon });
    a.observe(
        22_383,
        &Evidence::Enrollment {
            state: Milestone::Open,
            errno: None,
        },
    );
    a.observe(
        9_620_000,
        &Evidence::Request {
            dbm: None,
            retry: false,
        },
    );
    a.observe(
        9_620_050,
        &Evidence::Submitted {
            route: Route::Ap,
            accepted: true,
        },
    );
    let miss = Evidence::Status {
        reply: ReplyKind::Pairing,
        ack: false,
        netlink: false,
        rate_500kbps: None,
        retries: None,
    };
    a.observe(9_721_000, &miss);
    a.observe(
        9_721_020,
        &Evidence::Submitted {
            route: Route::Monitor,
            accepted: true,
        },
    );
    a.observe(9_822_000, &miss);
    a.observe(
        20_986_611,
        &Evidence::Step {
            step: Step::Association,
        },
    );
    a.observe(
        20_987_000,
        &Evidence::Enrollment {
            state: Milestone::AssociationReply,
            errno: None,
        },
    );
    a.observe(22_030_000, &Evidence::Polls { count: 127 });
    assert_eq!(a.resync_threshold(caps), None);
    a.observe(23_057_000, &Evidence::Polls { count: 252 });
    a.observe(69_000_000, &Evidence::Polls { count: 5877 });
    assert_eq!(a.resync_threshold(old), None);
    assert_eq!(a.resync_threshold(caps), Some(252));
    let result = a.result(69_727_000, End::Timeout);
    assert_eq!(result.grade, Grade::Fail);
    assert_eq!(result.pairing.unwrap().finding, Finding::NoHello);
    assert_eq!(
        a.comparisons(End::Timeout, caps),
        [
            Variant::MonitorFirst,
            Variant::ApOnly,
            Variant::NoStation,
            Variant::OtherRole
        ]
    );
    assert!(!a.host_fallback);
    a.observe(69_727_001, &Evidence::HostFallback { polls: 5877 });
    assert!(a.host_fallback);
    assert_eq!(a.resync_threshold(caps), Some(252));
    a.observe(
        69_727_002,
        &Evidence::Resync {
            polls: 252,
            trigger: pairing::ResyncTrigger::PollStall,
        },
    );
    assert_eq!(a.resync_threshold(caps), None);
    assert_eq!(
        a.result(69_727_003, End::Timeout).pairing.unwrap().finding,
        Finding::NoResync
    );
}

#[test]
fn an_existing_controller_does_not_prove_a_new_invitation_worked() {
    let mut trace = enrollment::Trace::default();
    trace.observe(
        1,
        &Evidence::Enrollment {
            state: Milestone::PreviouslySaved,
            errno: None,
        },
    );
    assert!(trace.previously_saved());
    assert!(!trace.authorized());
    trace.observe(
        2,
        &Evidence::Enrollment {
            state: Milestone::AlreadySaved,
            errno: None,
        },
    );
    assert!(trace.authorized());
    assert!(!trace.verified());
}

#[test]
fn dedicated_go_can_start_guided_trials() {
    let caps = interface::fixture::simulated_dedicated_go().selection();
    assert!(caps.dedicated && caps.dedicated_go);
    for goal in [Goal::Radio, Goal::Pair, Goal::Saved] {
        let trial = Config::select(caps, goal, Variant::Baseline, false, true, 36, true);
        assert!(
            trial.is_some_and(|config| config.go && !config.shared),
            "dedicated group owner rejected for {goal:?}"
        );
        let ap = config();
        assert_eq!(ap.baseline(caps, goal), trial);
        assert!(Config::select(caps, goal, Variant::Baseline, false, false, 36, true).is_none());
        let ordinary = simulated().selection();
        assert_eq!(
            trial.unwrap().baseline(ordinary, goal).map(|c| c.go),
            Some(false)
        );
        assert!(Config::select(ordinary, goal, Variant::Baseline, false, true, 36, true).is_none());
    }
}
