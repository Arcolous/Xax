// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

pub(in crate::session::wifi) use super::enrollment::Finding;
pub(in crate::session::wifi) use super::evidence::{Goal, Grade};
use super::{evidence::*, *};
use interface::fixture::simulated;
use std::fs;

pub(in crate::session::wifi) fn setup_events(
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<Vec<(bool, timing::ProtectedSetup)>> {
    Ok(events(run)?
        .into_iter()
        .filter_map(|event| match event {
            Evidence::ProtectedSetup {
                connected,
                counters,
            } => Some((connected, counters)),
            _ => None,
        })
        .collect())
}

pub(in crate::session::wifi) fn events(
    run: impl FnOnce() -> io::Result<()>,
) -> io::Result<Vec<Evidence>> {
    let _capture = Capture::start();
    run()?;
    drain_events()
}

pub(in crate::session::wifi) fn drain_events() -> io::Result<Vec<Evidence>> {
    let mut events = vec![];
    Capture::drain(|_, event| {
        events.push(event);
        Ok(())
    })?;
    Ok(events)
}

pub(in crate::session::wifi) fn input_result(goal: Goal, events: &[Evidence]) -> ResultSummary {
    let mut a = Assessment::new(goal, Variant::Baseline, 0);
    for (i, event) in events.iter().enumerate() {
        a.observe(i as u64, event);
    }
    assert!(!a.lost);
    a.result(events.len() as u64, End::Done)
}

#[test]
fn a_submitted_reply_does_not_prove_protected_reception_or_survive_reassociation() {
    let mut a = Assessment::new(Goal::Saved, Variant::Baseline, 0);
    for step in [
        Step::Beacon,
        Step::Association,
        Step::Hello,
        Step::Metadata,
        Step::Authentication,
        Step::Encryption,
        Step::Confirmed,
    ] {
        a.observe(1, &Evidence::Step { step });
    }
    // A truncated or older report can have neither a setup summary nor
    // an input frame. The host submission alone cannot pass encryption.
    assert!(
        a.result(1, End::Timeout)
            .checks
            .contains(&(Step::Encryption, Grade::Inconclusive))
    );
    for (fresh, expected) in [(0, Grade::Inconclusive), (1, Grade::Pass)] {
        a.observe(
            2,
            &Evidence::ProtectedSetup {
                connected: false,
                counters: timing::ProtectedSetup {
                    first_ack: Some(true),
                    fresh,
                    authenticated: fresh,
                    ..Default::default()
                },
            },
        );
        let result = a.result(3, End::Timeout);
        assert!(result.checks.contains(&(Step::Encryption, expected)));
        assert!(
            result
                .checks
                .contains(&(Step::ProtectedMetadata, Grade::Fail))
        );
    }
    a.observe(
        4,
        &Evidence::Failure {
            reason: Reason::MetadataTimeout,
        },
    );
    a.observe(
        5,
        &Evidence::Step {
            step: Step::Association,
        },
    );
    assert!(a.protected.is_none());
    assert_eq!(a.result(6, End::Timeout).last_failure, None);
}

#[test]
fn unfinished_capability_query_is_scoped_to_its_association() {
    let mut a = Assessment::new(Goal::Pair, Variant::Baseline, 0);
    for event in [
        Evidence::Step { step: Step::Beacon },
        Evidence::Enrollment {
            state: Milestone::Open,
            errno: None,
        },
        Evidence::Request {
            dbm: None,
            retry: false,
        },
        Evidence::Submitted {
            route: Route::Ap,
            accepted: true,
        },
    ] {
        a.observe(1, &event);
    }
    for event in [
        Evidence::SetupTx {
            command: SetupCommand::GetCapabilities,
            sequence: 4,
            submitted: true,
            errno: None,
        },
        Evidence::Failure {
            reason: Reason::CapabilitiesTimeout,
        },
    ] {
        for step in [
            Step::Association,
            Step::Hello,
            Step::Metadata,
            Step::Encryption,
            Step::Confirmed,
        ] {
            a.observe(2, &Evidence::Step { step });
        }
        assert_eq!(
            a.result(3, End::Timeout).pairing.unwrap().finding,
            Finding::NoProtectedMetadata
        );
        a.observe(4, &event);
        let result = a.result(5, End::Timeout);
        assert_eq!(
            result.pairing.unwrap().finding,
            Finding::NoProtectedCapabilities
        );
        assert!(
            result
                .checks
                .contains(&(Step::ProtectedCapabilities, Grade::Fail))
        );
        assert!(
            result
                .checks
                .contains(&(Step::Encryption, Grade::Inconclusive))
        );
    }
}

#[test]
fn setup_milestones_keep_old_event_names_and_require_evidence_from_this_association() {
    assert_eq!(Step::Encryption.milestone(), "Link key installed");
    assert_eq!(Step::Confirmed.milestone(), "Encryption reply submitted");
    assert_eq!(
        serde_json::to_string(&Step::Confirmed).unwrap(),
        r#""confirmed""#
    );
    assert_eq!(
        Step::ProtectedMetadata.milestone(),
        "Protected metadata verified"
    );
    let mut a = Assessment::new(Goal::Saved, Variant::Baseline, 0);
    for (i, proof) in [
        Evidence::FirstRx {
            kind: SetupRx::Fresh,
            signal_dbm: None,
        },
        Evidence::Step {
            step: Step::ProtectedMetadata,
        },
        Evidence::Step {
            step: Step::ProtectedCapabilities,
        },
    ]
    .into_iter()
    .enumerate()
    {
        let at = i as u64 * 10;
        for step in [
            Step::Beacon,
            Step::Association,
            Step::Hello,
            Step::Metadata,
            Step::Encryption,
        ] {
            a.observe(at, &Evidence::Step { step });
        }
        a.observe(
            at + 1,
            &Evidence::EncryptionReply {
                attempt: Confirmation::Initial,
                submitted: true,
            },
        );
        a.observe(
            at + 2,
            &Evidence::Step {
                step: Step::Confirmed,
            },
        );
        a.observe(
            at + 3,
            &Evidence::Status {
                reply: ReplyKind::Encryption,
                ack: true,
                netlink: false,
                rate_500kbps: None,
                retries: None,
            },
        );
        assert!(
            a.result(at + 4, End::Timeout)
                .checks
                .contains(&(Step::Encryption, Grade::Inconclusive))
        );
        a.observe(at + 5, &proof);
        let result = a.result(at + 6, End::Timeout);
        assert!(result.checks.contains(&(Step::Encryption, Grade::Pass)));
        assert_eq!(result.first_input_ms, None);
        assert_eq!(result.grade, Grade::Fail);
    }
}

#[test]
fn protected_setup_findings_distinguish_missing_windows_from_rejected_writes() {
    let mut c = timing::ProtectedSetup {
        deferred_poll: true,
        polls: 1,
        queued: 3,
        ..Default::default()
    };
    assert!(ui::protected_finding(&c).contains("deferred poll"));
    c.polls += 1;
    c.submitted += 1;
    c.queued -= 1;
    assert!(ui::protected_finding(&c).contains("reply windows"));
    c.rejected += 1;
    assert!(ui::protected_finding(&c).contains("rejected writes"));
    c.identify += 1;
    assert!(ui::protected_finding(&c).contains("submitted Identify"));
    c.invalid += 1;
    assert!(ui::protected_finding(&c).contains("failed validation"));
    c.authenticated += 1;
    assert!(ui::protected_finding(&c).contains("replay checks"));
    c.fresh += 1;
    assert!(ui::protected_finding(&c).contains("Fresh protected data"));
}

fn config() -> Config {
    Config {
        shared: false,
        play: Default::default(),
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

#[test]
fn unavailable_monitor_cannot_suspend_a_controller_trial_or_listen_on_all_interfaces()
-> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-capture-failure-XXXXXX")?;
    let path = dir.join("report");
    let mut log = submission(&path)?;
    log.enable_capture()?;
    let mut calls = 0;
    let mut run = |_: &mut Log, worker: Option<&air::Worker>| {
        assert!(worker.is_none());
        calls += 1;
        Ok(End::Timeout)
    };
    let mac = [0x62, 1, 2, 3, 4, 5];
    assert_eq!(
        log.monitor(0, mac, 1, true, &AtomicBool::new(false), &mut run)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    log.begin(Goal::Saved, Variant::Baseline)?;
    assert_eq!(
        log.monitor(0, mac, 1, false, &AtomicBool::new(false), &mut run)?,
        End::Timeout
    );
    assert_eq!(calls, 1);
    log.end(End::Timeout)?;
    log.finish(false)?;
    replay(&path, true)?;
    assert_eq!(fs::metadata(path.with_added_extension("pcap"))?.len(), 24);
    fs::remove_dir_all(dir)
}

fn submission_for(path: &Path, fixture: interface::fixture::Fixture) -> io::Result<Log> {
    let mut log = Log::create(path)?;
    log.add(Evidence::Card {
        selected: fixture.selection(),
        fixture: Box::new(fixture),
    })?;
    Ok(log)
}

#[derive(PartialEq)]
pub(in crate::session::wifi) enum Scenario {
    Generic,
    ExtendedGamepad,
    IntelFirstReply,
    IntelRecovery,
}

pub(in crate::session::wifi) fn enrollment(
    scenario: Scenario,
    run: impl FnOnce() -> io::Result<[Vec<Evidence>; 2]>,
) -> io::Result<()> {
    let intel = matches!(
        scenario,
        Scenario::IntelFirstReply | Scenario::IntelRecovery
    );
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
    let trials = {
        let _capture = Capture::start();
        run()?
    };
    for (goal, events) in [Goal::Pair, Goal::Reconnect].into_iter().zip(trials) {
        let config =
            Config::select(caps, goal, Variant::Baseline, false, false, channel, true).unwrap();
        assert_eq!(config.prepare_first_pairing, intel && goal == Goal::Pair);
        log.begin(goal, Variant::Baseline)?;
        log.add(Evidence::Plan { config })?;
        log.add(Evidence::Step { step: Step::Beacon })?;
        for event in events {
            log.add(event)?;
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
    let extended = scenario == Scenario::ExtendedGamepad;
    assert_eq!(body.contains("protected_metadata"), !extended);
    assert_eq!(body.contains("protected_capabilities"), extended);
    assert_eq!(body.contains("get_capabilities"), extended);
    assert_eq!(body.contains("capabilities_ack"), extended);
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
    // Exercise the non-adaptive comparison rules explicitly. The simulated
    // iwlwifi device now qualifies for progressive trials.
    caps.adaptive_setup = false;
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
    assert_eq!(result.grade, Grade::Inconclusive);
    assert!(result.checks.contains(&(Step::Input, Grade::Pass)));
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
    for step in [
        Step::Beacon,
        Step::Association,
        Step::Hello,
        Step::Encryption,
        Step::Confirmed,
        Step::ProtectedMetadata,
        Step::Input,
    ] {
        a.observe(2, &Evidence::Step { step });
    }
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
fn shared_replay_uses_the_separate_channel_only_for_shared_baselines() {
    let mut caps = simulated().selection();
    caps.shared_go = Some(true);
    caps.separate_channel = Some(1);
    let mut trial = config();
    trial.channel = 149;
    trial.shared = true;
    let shared = trial.baseline(caps, Goal::Saved).unwrap();
    assert_eq!((shared.go, shared.channel), (true, 1));
    trial.shared = false;
    assert_eq!(trial.baseline(caps, Goal::Saved).unwrap().channel, 149);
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

#[test]
fn receivers_preserve_delivery_and_pairing_policy_and_replay_protected_failure() -> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-receiver-XXXXXX")?;
    for pid in ["02fe", "02e6", "02f9", "091e"] {
        let path = dir.join(pid);
        let mut log = Log::create(&path)?;
        let adapter = usb::Adapter {
            pid: pid.into(),
            port: "private-port".into(),
            node: "/private-node".into(),
            driver: Some("mt76x2u".into()),
        };
        let info = receiver::Receiver::inspect(&adapter, &Ok(("private-name".into(), 15)), None);
        log.add(Evidence::Receiver { info })?;
        let mut card = simulated();
        card.receiver = true;
        card.report["driver"] = "mt76x2u".into();
        card.report["hardware"] = serde_json::json!({"bus":"usb","vendor":"045e","product":pid});
        card.mhz = None;
        let selected = card.selection();
        assert_eq!(
            card.policy(),
            hardware::tests::receiver(pid).receiver_policy(15, 15)?
        );
        assert!(selected.receiver && selected.dedicated);
        assert!(!selected.try_nl80211 && !selected.adaptive_setup && !selected.extended_monitor);
        assert!(selected.shared_go.is_none());
        assert_eq!(selected.monitor_retry, [false; 2]);
        assert_eq!(selected.temporary_station, [false; 2]);
        for variant in [
            Variant::StationDown,
            Variant::DriverRate,
            Variant::MonitorFirst,
            Variant::DriverUapsd,
        ] {
            assert!(Config::select(selected, Goal::Pair, variant, false, false, 1, true).is_none());
        }
        let config = Config::select(
            selected,
            Goal::Saved,
            Variant::Baseline,
            false,
            false,
            1,
            false,
        )
        .unwrap();
        log.add(Evidence::Card {
            selected,
            fixture: Box::new(card),
        })?;
        log.begin(Goal::Saved, Variant::Baseline)?;
        log.add(Evidence::Plan { config })?;
        for step in [
            Step::Beacon,
            Step::Association,
            Step::Hello,
            Step::Metadata,
            Step::Authentication,
            Step::IdentityVerified,
            Step::SecurityFinished,
            Step::Encryption,
            Step::Confirmed,
        ] {
            log.add(Evidence::Step { step })?;
        }
        log.add(Evidence::EncryptionReply {
            attempt: Confirmation::Initial,
            submitted: true,
        })?;
        let rejection = Some(ccmp::OpenError::ZeroPacketNumber);
        log.add(Evidence::ProtectedFrame {
            sequence: 44,
            tid: 1,
            retry: false,
            signal_dbm: Some(-74),
            body_bytes: 80,
            rejection,
        })?;
        log.add(Evidence::FirstRx {
            kind: SetupRx::InvalidProtected,
            signal_dbm: Some(-74),
        })?;
        log.add(Evidence::Failure {
            reason: Reason::MetadataTimeout,
        })?;
        log.add(Evidence::ProtectedSetup {
            connected: false,
            counters: timing::ProtectedSetup {
                queued: 3,
                invalid: 1,
                zero_packet_numbers: 1,
                first_rejection: rejection,
                polls_before: 54321,
                ..Default::default()
            },
        })?;
        log.add(Evidence::WirelessCapture {
            summary: air::Summary {
                channel: 1,
                ..Default::default()
            },
        })?;
        let a = log.end(End::Timeout)?;
        assert_eq!(a.grade(End::Timeout), Grade::Fail);
        assert_eq!(
            a.result(100, End::Timeout).last_failure,
            Some(Reason::MetadataTimeout)
        );
        assert_eq!(a.comparisons(End::Timeout, selected), [Variant::OtherBand]);
        assert_eq!(a.protected.unwrap().1.queued, 3);
        assert_eq!(a.protected.unwrap().1.first_rejection, rejection);
        log.finish(false)?;
        replay(&path, false)?;
        replay(&path, true)?;
        let text = fs::read_to_string(&path)?;
        for forbidden in ["private-", "polls_before", "54321", "secret-network"] {
            assert!(!text.contains(forbidden));
        }
    }
    fs::remove_dir_all(dir)
}

#[test]
fn receiver_report_survives_missing_station_and_never_serializes_live_user_data() -> io::Result<()>
{
    let dir = nix::unistd::mkdtemp("/tmp/xax-usb-report-XXXXXX")?;
    for (i, driver) in [
        None,
        Some("xone-dongle"),
        Some("mt76x2u"),
        Some("private-driver"),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.join(i.to_string());
        let mut log = Log::create(&path)?;
        let adapter = usb::Adapter {
            pid: "02fe".into(),
            port: "private-port".into(),
            node: "/private-node".into(),
            driver: driver.map(str::to_owned),
        };
        let live = status::Snapshot {
            transport: Some(status::Transport::DirectUsb),
            channel: Some(36),
            connected: 1,
            wifi_service: Some(status::WifiState::Failed {
                reason: "private-error".into(),
                retry: status::Retry::NextCheck,
            }),
            usb: Some(usb::Stats {
                resets: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        let info = receiver::Receiver::inspect(
            &adapter,
            &Err(io::ErrorKind::NetworkDown.into()),
            Some(&live),
        );
        log.add(Evidence::Receiver { info })?;
        log.add(Evidence::WirelessCapture {
            summary: air::Summary {
                independent: true,
                channel: 36,
                ..Default::default()
            },
        })?;
        log.finish(true)?;
        replay(&path, false)?;
        let text = fs::read_to_string(path)?;
        assert!(
            text.contains("\"resets\":3")
                && text.contains("\"blocked\":true")
                && text.contains("\"direct_usb\":true")
        );
        assert!(!text.contains("private-"));
    }
    fs::remove_dir_all(dir)
}

#[test]
fn replay_understands_dual_traces_and_session_only_usb_without_packet_files() -> io::Result<()> {
    let dir = nix::unistd::mkdtemp("/tmp/xax-compare-replay-XXXXXX")?;
    let wifi = dir.join("wifi.jsonl");
    let usb = dir.join("direct.jsonl");
    let mut log = submission(&wifi)?;
    log.begin(Goal::Saved, Variant::Baseline)?;
    log.add(Evidence::Plan { config: config() })?;
    for step in [
        Step::Beacon,
        Step::Association,
        Step::Encryption,
        Step::Confirmed,
    ] {
        log.add(Evidence::Step { step })?;
    }
    log.add(Evidence::Host {
        at_us: 0,
        event: host::Event::McuResponse,
    })?;
    let mut t = correlate::Trial::default();
    t.observe(
        1,
        &Evidence::EncryptionReply {
            attempt: Confirmation::Initial,
            submitted: true,
        },
    );
    t.observe(
        2,
        &Evidence::ProtectedSetup {
            connected: false,
            counters: Default::default(),
        },
    );
    for details in t.compare(None, None, 3, true) {
        log.add(Evidence::Delivery {
            details: Box::new(details),
        })?;
    }
    for independent in [false, true] {
        log.add(Evidence::WirelessCapture {
            summary: air::Summary {
                channel: 36,
                independent,
                ..Default::default()
            },
        })?;
    }
    log.end(End::Timeout)?;
    log.finish(false)?;

    let mut log = submission(&usb)?;
    let mac = [0x62, 55, 66, 77, 88, 99];
    let snapshot = || status::Snapshot {
        usb: Some(Default::default()),
        channel: Some(36),
        ..Default::default()
    };
    let boot = Some(crate::radio::UsbBoot::ColdUpload);
    let _ = telemetry(mac, snapshot(), boot, None)?;
    associated();
    installed();
    confirmed();
    metadata(true, 286, true);
    delivered();
    let (_, sample): (Mac, live::Sample) =
        serde_json::from_str(&telemetry(mac, snapshot(), boot, None)?)?;
    log.sample(sample)?;
    log.finish(false)?;
    assert!(!fs::read_to_string(&usb)?.contains("55,66,77,88,99"));
    assert_eq!(fs::read_dir(&dir)?.count(), 2);
    replay(&wifi, true)?;
    compare(&wifi, &usb)?;
    fs::remove_dir_all(dir)
}

#[test]
fn calibration_requires_one_card_and_rejects_receiver_or_capture_options() {
    for args in [
        vec![],
        vec!["--port", "1-2"],
        vec!["--from-tray"],
        vec!["wlan0", "wlan1"],
        vec!["wlan0", "--report-only"],
        vec!["wlan0", "--capture"],
        vec!["wlan0", "--channel", "36"],
        vec!["wlan0", "--observer", "wlan1"],
    ] {
        let args = args.into_iter().map(String::from).collect::<Vec<_>>();
        let err = command(&args, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("calibrate INTERFACE"));
    }
}

#[test]
fn replay_retains_only_verified_timing_and_requires_a_matching_reconnect() -> io::Result<()> {
    use calibration::{Pace, Play, Sample};
    let dir = nix::unistd::mkdtemp("/tmp/xax-calibration-XXXXXX")?;
    let path = dir.join("calibration");
    let mut log = submission(&path)?;
    let play = Play {
        pace: Pace::Long,
        driver_rate: None,
    };
    let sample = Sample {
        play,
        intervals: 490,
        reports: 440,
        p95_us: 8500,
        max_us: 13000,
        active: true,
        delay_us: Some(600),
        sent: 41,
        ..Sample::default()
    };
    // A measured baseline can be usable without a better timing to save.
    log.begin(Goal::Saved, Variant::Baseline)?;
    log.add(Evidence::Plan { config: config() })?;
    for step in [
        Step::Association,
        Step::Encryption,
        Step::Confirmed,
        Step::ProtectedMetadata,
        Step::Input,
    ] {
        log.add(Evidence::Step { step })?;
    }
    log.add(Evidence::Sample {
        reports: 440,
        active: true,
        signal_dbm: None,
        max_gap_us: None,
        timing: serde_json::Value::Null,
    })?;
    log.add(Evidence::Pacing {
        sample: Sample {
            play: Play::default(),
            ..sample
        },
        selected: false,
    })?;
    let baseline = log.end(End::Done)?;
    assert_eq!(baseline.grade(End::Done), Grade::Pass);
    assert!(baseline.pacing.is_none());
    assert_eq!(baseline.config, Some(config()));
    log.begin(Goal::Saved, Variant::Baseline)?;
    log.add(Evidence::Plan { config: config() })?;
    log.add(Evidence::Pacing {
        sample,
        selected: true,
    })?;
    let a = log.end(End::Done)?;
    assert!(a.pacing.is_some());
    let config = a.config.unwrap();
    assert_eq!(config.play, play);
    for (s, verified) in [
        (
            Sample {
                active: false,
                ..sample
            },
            false,
        ),
        (
            Sample {
                play: Play::default(),
                ..sample
            },
            false,
        ),
        (sample, true),
    ] {
        log.begin(Goal::Reconnect, Variant::Baseline)?;
        log.add(Evidence::Plan { config })?;
        log.add(Evidence::Pacing {
            sample: s,
            selected: true,
        })?;
        let a = log.end(End::Done)?;
        assert_eq!(a.pacing.is_some(), verified);
        assert_eq!(a.config, Some(config));
    }
    log.finish(false)?;
    drop(log);
    replay(&path, true)?;
    fs::remove_dir_all(dir)
}

// Drive the live trial observer with the recording transport.
pub(in crate::session::wifi) fn progress<T: Air>(
    start: Instant,
    goal: Goal,
) -> impl FnMut(&mut Session<Wifi<T>>, Instant) -> bool {
    let mut progress = trial::Progress::new(goal, start);
    move |s, now| match progress.observe(s, now, &mut true) {
        None => false,
        Some(End::Done) => true,
        Some(other) => panic!("unexpected calibration end {other:?}"),
    }
}

#[test]
fn generic_early_station_trial_needs_two_clear_misses_and_support_on_the_current_band() {
    let mut fixture = simulated();
    fixture.report["driver"] = "generic".into();
    let mut caps = fixture.selection();
    let mut a = Assessment::new(Goal::Pair, Variant::Baseline, 0);
    let plan = config();
    a.observe(1, &Evidence::Plan { config: plan });
    a.observe(2, &Evidence::Step { step: Step::Beacon });
    a.observe(
        3,
        &Evidence::Request {
            dbm: None,
            retry: false,
        },
    );
    for route in [Route::Ap, Route::Monitor] {
        a.observe(
            4,
            &Evidence::Submitted {
                route,
                accepted: true,
            },
        );
        assert!(
            !a.comparisons(End::Timeout, caps)
                .contains(&Variant::EarlyStation)
        );
        a.observe(
            5,
            &Evidence::Status {
                reply: ReplyKind::Pairing,
                ack: false,
                netlink: false,
                rate_500kbps: None,
                retries: None,
            },
        );
    }
    assert_eq!(
        a.comparisons(End::Timeout, caps).first(),
        Some(&Variant::EarlyStation)
    );
    let early = plan
        .change(caps, Goal::Pair, Variant::EarlyStation)
        .unwrap();
    assert_eq!(
        early,
        Config {
            prepare_first_pairing: true,
            ..plan
        }
    );
    assert!(
        plan.change(caps, Goal::Saved, Variant::EarlyStation)
            .is_none()
    );
    caps.temporary_station[pairing::band(plan.channel)] = false;
    assert!(
        plan.change(caps, Goal::Pair, Variant::EarlyStation)
            .is_none()
    );
}
