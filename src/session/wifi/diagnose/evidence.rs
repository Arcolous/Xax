// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Live tests and offline replay use the same evidence and scoring rules.
//! No wall clock, paths, untrusted text or device addresses in events.
use super::*;
use interface::fixture::{Fixture, Selection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;

pub(super) const SCHEMA: u8 = 1;

macro_rules! labels {
    ($name:ident { $($item:ident),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all="snake_case")]
        pub(in crate::session::wifi) enum $name { $($item),+ }
    }
}

labels!(Goal {
    Radio,
    Pair,
    Saved,
    Reconnect
});
labels!(Variant {
    Baseline,
    OtherRole,
    StationDown,
    DriverRate,
    DriverUapsd,
    HostDelivery,
    FixedRate,
    DeferredStation,
    EarlyStation,
    MonitorFirst,
    ApOnly,
    NoStation,
    OtherBand
});
labels!(Grade {
    Pass,
    Fail,
    Skipped,
    Inconclusive
});
labels!(Step {
    Discovery,
    Capture,
    Observer,
    Capabilities,
    Consent,
    Service,
    Station,
    NetworkManager,
    Reservation,
    Profile,
    Inputs,
    Isolation,
    Planning,
    Prepare,
    CreateAp,
    CreateMonitor,
    StartAp,
    Bind,
    Beacon,
    Pairing,
    Transmission,
    Association,
    Hello,
    Identify,
    Metadata,
    Authentication,
    IdentityVerified,
    SecurityFinished,
    Encryption,
    Confirmed,
    ProtectedMetadata,
    ProtectedCapabilities,
    Input,
    Motion,
    Idle,
    Resume,
    Rumble,
    Triggers,
    Reconnect,
    Coexistence,
    Cleanup,
    RestoreService,
    Comparison
});
labels!(Reason {
    Complete,
    ReadOnly,
    Declined,
    NoCard,
    Blocked,
    Busy,
    Dongle,
    Reset,
    Inactive,
    AuthenticationFailed,
    NoActiveStatus,
    NoInput,
    Configuration,
    MetadataTimeout,
    CapabilitiesTimeout,
    CapabilitiesRejected,
    MetadataRejected,
    LinuxInput,
    PermissionDenied,
    Unsupported,
    Invalid,
    Missing,
    Conflict,
    NoProfile,
    Ineligible,
    Error,
    Timeout,
    NoSignal,
    Unresponsive,
    Disassociation,
    SilentBeforeHello,
    TransmitFailed,
    Interrupted,
    StationChanged,
    Stalled,
    MissingEvidence,
    Unavailable,
    Unstable,
    Approval,
    Reported
});
labels!(ReplyKind {
    Pairing,
    Association,
    Identify,
    Encryption
});
labels!(Confirmation {
    Initial,
    RepeatedRequest,
    NegativeAckRetry
});
labels!(SetupCommand {
    Pause,
    Start,
    Identify,
    IdentifyRetry,
    MetadataAck,
    GetCapabilities,
    CapabilitiesAck,
    Other
});
labels!(SetupRx {
    Poll,
    RepeatedPoll,
    Clear,
    InvalidProtected,
    Authenticated,
    Fresh
});
labels!(Route {
    Ap,
    Monitor,
    TemporaryStation
});
labels!(End {
    Done,
    Timeout,
    Interrupted,
    Error,
    Ineligible,
    Stalled,
    Changed,
    Disconnected,
    Approval
});

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::session::wifi) struct Config {
    pub shared: bool,
    pub go: bool,
    pub channel: u8,
    pub up: bool,
    pub driver_rate: bool,
    #[serde(default)]
    pub play: calibration::Play,
    pub driver_uapsd: bool,
    pub monitor_first: bool,
    pub monitor_retry: bool,
    pub temporary_station: bool,
    #[serde(default)]
    pub prepare_first_pairing: bool,
}

impl Config {
    pub(super) fn radio(&self) -> (bool, u8, bool) {
        (self.go, self.channel, self.up)
    }

    // Recompute the default role from the captured capabilities. A recorded
    // trial may have deliberately selected an alternate role.
    pub(super) fn baseline(self, caps: Selection, goal: Goal) -> Option<Self> {
        let go = if self.shared {
            caps.shared_go
        } else {
            caps.dedicated.then_some(caps.dedicated_go)
        }?;
        Self::select(
            caps,
            goal,
            Variant::Baseline,
            self.shared,
            go,
            if self.shared {
                caps.separate_channel.unwrap_or(self.channel)
            } else {
                self.channel
            },
            self.up,
        )
    }

    // Radio admission (including the mandatory GO guard) is rechecked on
    // the live station. These are the remaining deterministic TX choices.
    pub fn select(
        caps: Selection,
        goal: Goal,
        variant: Variant,
        shared: bool,
        go: bool,
        channel: u8,
        up: bool,
    ) -> Option<Self> {
        if caps.receiver
            && (shared || go || !matches!(variant, Variant::Baseline | Variant::OtherBand))
        {
            return None;
        }
        let band = pairing::band(channel);
        if (shared && caps.require_go && !go)
            || (!shared && (!caps.dedicated || caps.dedicated_go != go))
        {
            return None;
        }
        let c = Self {
            shared,
            go,
            channel,
            up,
            driver_rate: caps.driver_rate,
            play: calibration::Play::default(),
            driver_uapsd: caps.driver_uapsd,
            monitor_first: false,
            monitor_retry: caps.monitor_retry[band],
            temporary_station: caps.temporary_station[band],
            prepare_first_pairing: caps.prepare_first_pairing && caps.temporary_station[band],
        };
        c.change(caps, goal, variant)
    }

    // Apply just the requested change to an already admitted configuration.
    pub(super) fn change(self, caps: Selection, goal: Goal, variant: Variant) -> Option<Self> {
        use Variant::*;
        let mut c = self;
        match variant {
            DriverUapsd if caps.can_test_uapsd => {
                c.driver_uapsd = true;
                c.driver_rate = true;
            }
            DriverUapsd => return None,
            HostDelivery | FixedRate => {
                c.driver_uapsd = false;
                c.driver_rate = variant == HostDelivery;
            }
            DriverRate => c.driver_rate = true,
            EarlyStation
                if !caps.adaptive_setup
                    || !c.temporary_station
                    || goal != Goal::Pair
                    || !caps.temporary_station[pairing::band(c.channel)] =>
            {
                return None;
            }
            EarlyStation => c.prepare_first_pairing = true,
            DeferredStation if !caps.prepare_first_pairing || !c.temporary_station => return None,
            MonitorFirst if c.monitor_retry => {
                c.monitor_first = true;
                c.temporary_station = false;
            }
            NoStation if c.temporary_station => c.temporary_station = false,
            ApOnly => {
                c.monitor_first = false;
                c.temporary_station = false;
                c.monitor_retry = false;
            }
            MonitorFirst | NoStation => return None,
            _ => (),
        }
        c.prepare_first_pairing &= goal == Goal::Pair
            && (caps.prepare_first_pairing || caps.adaptive_setup)
            && c.temporary_station
            && variant != DeferredStation;
        Some(c)
    }

    pub fn pairing(self) -> pairing::Support {
        if self.monitor_first {
            pairing::Support::MonitorFirst
        } else if self.temporary_station {
            pairing::Support::Station
        } else if self.monitor_retry {
            pairing::Support::MonitorRetry
        } else {
            pairing::Support::ApOnly
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "event")]
pub(in crate::session::wifi) enum Evidence {
    Delivery {
        details: Box<correlate::Delivery>,
    },
    Host {
        at_us: u64,
        #[serde(rename = "kind")]
        event: host::Event,
    },
    Live {
        sample: live::Sample,
    },
    WirelessCapture {
        summary: air::Summary,
    },
    Receiver {
        info: receiver::Receiver,
    },
    ProtectedSetup {
        connected: bool,
        counters: timing::ProtectedSetup,
    },
    EncryptionReply {
        attempt: Confirmation,
        submitted: bool,
    },
    UnmatchedTx {
        copy: MonitorCopy,
    },
    ProtectedFrame {
        sequence: u16,
        tid: u8,
        retry: bool,
        signal_dbm: Option<i8>,
        body_bytes: usize,
        rejection: Option<ccmp::OpenError>,
    },
    SetupTx {
        command: SetupCommand,
        sequence: u16,
        submitted: bool,
        errno: Option<i32>,
    },
    FirstRx {
        kind: SetupRx,
        signal_dbm: Option<i8>,
    },
    Header {
        schema: u8,
        xax: String,
        release: bool,
    },
    Card {
        fixture: Box<Fixture>,
        selected: Selection,
    },
    Check {
        step: Step,
        grade: Grade,
        reason: Reason,
        errno: Option<i32>,
    },
    Requested {
        goal: Goal,
        shared: bool,
    },
    Profile {
        empty: bool,
    },
    Enrollment {
        state: Milestone,
        errno: Option<i32>,
    },
    Begin {
        goal: Goal,
        variant: Variant,
    },
    Plan {
        config: Config,
    },
    Step {
        step: Step,
    },
    Kernel {
        command: u8,
        errno: i32,
        attribute: Option<u16>,
        offset: Option<u32>,
        missing: Option<u32>,
    },
    Failure {
        reason: Reason,
    },
    Request {
        dbm: Option<i8>,
        retry: bool,
    },
    SendError {
        route: Route,
        subtype: u16,
        errno: Option<i32>,
        timed_out: bool,
    },
    Submitted {
        route: Route,
        accepted: bool,
    },
    Status {
        reply: ReplyKind,
        ack: bool,
        netlink: bool,
        rate_500kbps: Option<u8>,
        retries: Option<u8>,
    },
    Metadata {
        protected: bool,
        bytes: usize,
        accepted: bool,
    },
    Controller {
        vendor: u16,
        product: u16,
        firmware: [u16; 4],
    },
    InputSize {
        advertised: usize,
        received: usize,
    },
    Transfer {
        security: bool,
        sending: bool,
        done: usize,
        total: usize,
    },
    Polls {
        count: u32,
    },
    // Older logs switched from U-APSD on a live association.
    HostFallback {
        polls: u32,
    },
    Resync {
        polls: u32,
        trigger: pairing::ResyncTrigger,
    },
    Removed {
        polls: u32,
    },
    Pacing {
        sample: calibration::Sample,
        selected: bool,
    },
    Sample {
        reports: u64,
        active: bool,
        signal_dbm: Option<i8>,
        max_gap_us: Option<u64>,
        timing: Value,
    },
    Link {
        station_rx: u64,
        carrier_changes: u64,
    },
    Isolation {
        phase: interface::isolation::Phase,
        station_rx: u64,
        monitor_rx: u64,
        misses: u8,
    },
    Transport {
        counters: Value,
    },
    Overflow {
        lost: u64,
    },
    End {
        cause: End,
        result: ResultSummary,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comparison: Option<Comparison>,
    },
    Finished {
        interrupted: bool,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub seq: u64,
    pub us: u64,
    pub attempt: u16,
    pub data: Evidence,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::session::wifi) struct ResultSummary {
    pub grade: Grade,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing: Option<enrollment::Report>,
    pub step: Step,
    pub elapsed_ms: u64,
    pub first_input_ms: Option<u64>,
    pub association_to_input_ms: Option<u64>,
    pub pairing_to_association_ms: Option<u64>,
    pub last_failure: Option<Reason>,
    pub checks: Vec<(Step, Grade)>,
    pub reports: u64,
    pub polls: u32,
    pub associations: u32,
    pub ack_reports: u32,
    pub negative_reports: u32,
    pub active: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::session::wifi) struct Comparison {
    pub reference: u16,
    pub reference_variant: Variant,
    pub reference_grade: Grade,
    pub newly_passing: Vec<Step>,
    pub no_longer_passing: Vec<Step>,
    pub association_to_input_delta_ms: Option<i64>,
}

// Compare like-for-like only. The first reconnect can use the setting
// that got through setup, so it has its own reference trial.
struct Reference {
    goal: Goal,
    attempt: u16,
    variant: Variant,
    grade: Grade,
    passed: Vec<Step>,
    association_to_input_ms: Option<u64>,
}

#[derive(Default)]
pub(super) struct Comparisons {
    reference: Option<Reference>,
}

impl Comparisons {
    pub fn compare(
        &mut self,
        attempt: u16,
        a: &Assessment,
        r: &ResultSummary,
    ) -> Option<Comparison> {
        if r.grade == Grade::Skipped {
            return None;
        }
        let passed: Vec<_> = r
            .checks
            .iter()
            .filter_map(|(step, grade)| (*grade == Grade::Pass).then_some(*step))
            .collect();
        if let Some(first) = &self.reference
            && first.goal == a.goal
        {
            let added = |now: &[Step], then: &[Step]| {
                now.iter().filter(|s| !then.contains(s)).copied().collect()
            };
            return Some(Comparison {
                reference: first.attempt,
                reference_variant: first.variant,
                reference_grade: first.grade,
                newly_passing: added(&passed, &first.passed),
                no_longer_passing: added(&first.passed, &passed),
                association_to_input_delta_ms: r
                    .association_to_input_ms
                    .zip(first.association_to_input_ms)
                    .map(|(new, old)| new as i64 - old as i64),
            });
        }
        self.reference = Some(Reference {
            goal: a.goal,
            attempt,
            variant: a.variant,
            grade: r.grade,
            passed,
            association_to_input_ms: r.association_to_input_ms,
        });
        None
    }
}

// Keep file writes off the packet dispatch path. Only the diagnostic thread
// records these markers. A flood cannot grow memory without bound.
struct Queue {
    pending: Vec<(Instant, Evidence)>,
    lost: u64,
    probe: bool,
    power_on: bool,
    // Reserve a separate budget for the encryption reply so repeated
    // association or pairing reports cannot hide it.
    copies: [u8; 2],
}
thread_local! {static EVENTS:RefCell<Option<Queue>> = const { RefCell::new(None) };}

pub(in crate::session) fn guiding() -> bool {
    EVENTS.with_borrow(Option::is_some)
}

pub(super) struct Capture;
impl Capture {
    pub fn start() -> Self {
        EVENTS.with_borrow_mut(|slot| {
            *slot = Some(Queue {
                pending: Vec::with_capacity(128),
                lost: 0,
                probe: false,
                power_on: false,
                copies: [0; 2],
            })
        });
        Self
    }
    pub fn drain(mut save: impl FnMut(Instant, Evidence) -> io::Result<()>) -> io::Result<()> {
        EVENTS.with_borrow_mut(|slot| {
            if let Some(queue) = slot {
                for (at, point) in queue.pending.drain(..) {
                    save(at, point)?;
                }
                if queue.lost != 0 {
                    save(
                        Instant::now(),
                        Evidence::Overflow {
                            lost: std::mem::take(&mut queue.lost),
                        },
                    )?;
                }
            }
            Ok(())
        })
    }
}
impl Drop for Capture {
    fn drop(&mut self) {
        EVENTS.with_borrow_mut(|slot| *slot = None);
    }
}

pub(in crate::session::wifi) fn mark(event: Evidence) {
    live::observe(&event);
    EVENTS.with_borrow_mut(|slot| {
        if let Some(q) = slot {
            match &event {
                Evidence::Step {
                    step: Step::Association,
                } => q.copies = [0; 2],
                Evidence::UnmatchedTx { copy } => {
                    let n = &mut q.copies[usize::from(copy.reply == ReplyKind::Encryption)];
                    if *n >= 8 {
                        return;
                    }
                    *n += 1;
                }
                _ => (),
            }
            // Discovery traffic can repeat rapidly while the user holds sync.
            if let Evidence::Enrollment { state, .. } = &event {
                match state {
                    Milestone::Probe if std::mem::replace(&mut q.probe, true) => return,
                    Milestone::PowerOn if std::mem::replace(&mut q.power_on, true) => return,
                    _ => (),
                }
            }
            if q.pending.len() < 128 {
                q.pending.push((Instant::now(), event));
            } else {
                q.lost += 1;
            }
        }
    });
}

pub(in crate::session::wifi) fn step(step: Step) {
    mark(Evidence::Step { step });
}

pub(super) struct Assessment {
    pub goal: Goal,
    pub variant: Variant,
    pub config: Option<Config>,
    pub pacing: Option<calibration::Sample>,
    measured_motion: bool,
    pub start: u64,
    pub stage: Step,
    pub radio: bool,
    pub request: bool,
    pub hello: bool,
    pub installed: bool,
    pub protected: Option<(bool, timing::ProtectedSetup)>,
    pub timeline: transport::SetupTimeline,
    pub first: Option<u64>,
    pub reports: u64,
    pub active: bool,
    pub input_size: Option<(usize, usize)>,
    pub polls: u32,
    pub associations: u32,
    pub ack: u32,
    pub negative: u32,
    pub lost: bool,
    uncertain: bool,
    refused: Option<i32>,
    sustained_polls: bool,
    association_replied: bool,
    pub unstable: bool,
    pub poll_stall: Option<u32>,
    pub host_fallback: bool,
    pub seen: Vec<Step>,
    pub(super) discovery_step: Step,
    last_failure: Option<Reason>,
    requested: Option<u64>,
    associated: Option<u64>,
    paired_ms: Option<u64>,
    reply_submitted: bool,
    station_rx: Option<u64>,
    changed: bool,
    submitted: bool,
    pub enrollment: enrollment::Trace,
}

impl Assessment {
    pub fn new(goal: Goal, variant: Variant, start: u64) -> Self {
        Self {
            goal,
            variant,
            config: None,
            pacing: None,
            measured_motion: false,
            start,
            stage: Step::Planning,
            radio: false,
            request: false,
            hello: false,
            installed: false,
            protected: None,
            timeline: transport::SetupTimeline::default(),
            first: None,
            reports: 0,
            active: false,
            input_size: None,
            polls: 0,
            associations: 0,
            ack: 0,
            negative: 0,
            lost: false,
            uncertain: false,
            refused: None,
            sustained_polls: false,
            association_replied: false,
            unstable: false,
            poll_stall: None,
            host_fallback: false,
            seen: Vec::new(),
            discovery_step: Step::ProtectedMetadata,
            last_failure: None,
            requested: None,
            associated: None,
            paired_ms: None,
            reply_submitted: false,
            station_rx: None,
            changed: false,
            submitted: false,
            enrollment: enrollment::Trace::default(),
        }
    }

    pub fn observe(&mut self, us: u64, e: &Evidence) {
        if self.goal == Goal::Pair {
            self.enrollment.observe(us, e);
        }
        self.timeline.observe(us, e);
        match e {
            Evidence::ProtectedSetup {
                connected,
                counters,
            } => self.protected = Some((*connected, *counters)),
            Evidence::Plan { config } => self.config = Some(*config),
            Evidence::Step { step } => {
                if !self.seen.contains(step) {
                    self.seen.push(*step);
                }
                self.stage = *step;
                match step {
                    Step::Beacon => self.radio = true,
                    Step::Association => {
                        self.associations += 1;
                        self.associated = Some(us);
                        self.refused = None;
                        self.association_replied = false;
                        self.sustained_polls = false;
                        self.hello = false;
                        self.installed = false;
                        self.reply_submitted = false;
                        self.protected = None;
                        self.timeline = transport::SetupTimeline::default();
                        self.discovery_step = Step::ProtectedMetadata;
                        self.last_failure = None;
                        self.first = None;
                        self.reports = 0;
                        self.active = false;
                        self.input_size = None;
                        self.pacing = None;
                        self.measured_motion = false;
                        self.polls = 0;
                        self.seen.retain(|s| {
                            !matches!(
                                s,
                                Step::Hello
                                    | Step::Identify
                                    | Step::Metadata
                                    | Step::Authentication
                                    | Step::IdentityVerified
                                    | Step::SecurityFinished
                                    | Step::Encryption
                                    | Step::Confirmed
                                    | Step::ProtectedMetadata
                                    | Step::ProtectedCapabilities
                                    | Step::Input
                                    | Step::Motion
                                    | Step::Idle
                                    | Step::Resume
                            )
                        });
                        if let Some(at) = self.requested {
                            self.paired_ms.get_or_insert(us.saturating_sub(at) / 1000);
                        }
                    }
                    Step::Hello => self.hello = true,
                    Step::Encryption => self.installed = true,
                    Step::Confirmed => self.reply_submitted = self.installed,
                    Step::ProtectedMetadata | Step::ProtectedCapabilities => {
                        self.discovery_step = *step;
                    }
                    Step::Input
                        if self.reply_submitted
                            && self.associated.is_some()
                            && self.seen.contains(&self.discovery_step) =>
                    {
                        self.first.get_or_insert(us);
                    }
                    _ => (),
                }
            }
            Evidence::Request { .. } => {
                self.request = true;
                self.requested.get_or_insert(us);
            }
            Evidence::Enrollment {
                state: Milestone::AssociationReply,
                ..
            } => self.association_replied = true,
            // A trial may end before the reply or timeout. The command
            // identifies which step to check, but cannot pass that check.
            Evidence::SetupTx {
                command: SetupCommand::GetCapabilities,
                ..
            } => self.discovery_step = Step::ProtectedCapabilities,
            Evidence::Failure { reason } => {
                if matches!(
                    reason,
                    Reason::CapabilitiesTimeout | Reason::CapabilitiesRejected
                ) {
                    self.discovery_step = Step::ProtectedCapabilities;
                }
                self.last_failure = Some(*reason);
            }
            Evidence::Submitted { accepted: true, .. } => {
                self.submitted = true;
                self.refused = None;
            }
            Evidence::Link {
                station_rx,
                carrier_changes,
            } => {
                self.station_rx = Some(*station_rx);
                self.changed |= *carrier_changes != 0;
            }
            Evidence::Status { ack, .. } => {
                if *ack {
                    self.ack += 1
                } else {
                    self.negative += 1
                }
            }
            Evidence::HostFallback { polls } => {
                self.polls = self.polls.max(*polls);
                self.host_fallback = true;
            }
            Evidence::Resync { .. } => {
                self.poll_stall = None;
                self.sustained_polls = false;
                self.requested = None;
                self.paired_ms = None;
            }
            Evidence::Polls { count } | Evidence::Removed { polls: count } => {
                let receiving = *count > self.polls;
                self.polls = self.polls.max(*count);
                if matches!(e, Evidence::Polls { .. })
                    && !self.hello
                    && !self.installed
                    && let Some(at) = self.associated
                    && peer::poll_stall(Duration::from_micros(us.saturating_sub(at)), *count)
                {
                    self.sustained_polls |= receiving;
                    if self.enrollment.could_resync(us) {
                        self.poll_stall.get_or_insert(*count);
                    }
                }
            }
            Evidence::Pacing { sample, selected } if sample.usable() => {
                if let Some(config) = &mut self.config
                    && !config.driver_uapsd
                    && (self.goal != Goal::Reconnect || sample.play == config.play)
                {
                    // A usable baseline can still win the comparison. Only
                    // retain new settings after the separate verification.
                    self.measured_motion = true;
                    if *selected {
                        config.play = sample.play;
                        self.pacing = Some(*sample);
                    }
                }
            }
            Evidence::InputSize {
                advertised,
                received,
            } => self.input_size = Some((*advertised, *received)),
            Evidence::Sample {
                reports,
                active,
                timing,
                ..
            } => {
                self.reports = self.reports.max(*reports);
                self.active |= *active;
                // A large wake gap while moving is worth investigating.
                // A resting controller can legitimately send very few reports.
                if *active
                    && timing["polling"]["max_us"]
                        .as_u64()
                        .is_some_and(|n| n >= 250_000)
                {
                    self.unstable = true;
                }
            }
            Evidence::SendError {
                subtype,
                errno,
                timed_out,
                ..
            } => {
                if !timed_out
                    && matches!(*errno, Some(nix::libc::EINVAL | nix::libc::EOPNOTSUPP))
                    && (*subtype == 0x10
                        || (*subtype == 0x70 && self.associations == 0 && self.request))
                {
                    self.refused = *errno;
                } else {
                    self.uncertain = true;
                }
            }
            Evidence::Overflow { .. } => self.lost = true,
            _ => (),
        }
    }

    pub fn resync_threshold(&self, caps: Selection) -> Option<u32> {
        self.poll_stall.filter(|_| {
            caps.retry_missed_pairing && !self.hello && self.enrollment.missed_both() && !self.lost
        })
    }

    pub fn grade(&self, cause: End) -> Grade {
        // Older logs only prove first input. Calibration has its own
        // measured, verified motion windows instead of an idle exercise.
        let input = self.first.is_some()
            && self.reports > 0
            && self.reply_submitted
            && (self.measured_motion
                || [Step::Motion, Step::Idle, Step::Resume]
                    .iter()
                    .all(|step| self.seen.contains(step)));
        let complete = match self.goal {
            Goal::Radio => self.radio,
            Goal::Pair => self.request && self.submitted && self.enrollment.verified() && input,
            _ => input,
        };
        match cause {
            End::Ineligible => Grade::Skipped,
            End::Interrupted | End::Changed | End::Approval => Grade::Inconclusive,
            End::Done if self.lost => Grade::Inconclusive,
            End::Done if self.unstable || self.changed => Grade::Fail,
            End::Done if !complete => Grade::Inconclusive,
            End::Done => Grade::Pass,
            End::Timeout if self.associations == 0 && !self.request => Grade::Inconclusive,
            _ => Grade::Fail,
        }
    }

    fn checks(&self, cause: End) -> Vec<(Step, Grade)> {
        use Grade::*;
        let mut checks = Vec::new();
        let missing = if matches!(
            cause,
            End::Interrupted | End::Ineligible | End::Changed | End::Approval
        ) || self.lost
        {
            Inconclusive
        } else {
            Fail
        };
        checks.push((
            Step::Beacon,
            if self.radio {
                Pass
            } else if cause == End::Ineligible {
                Skipped
            } else {
                missing
            },
        ));
        checks.push((
            Step::Pairing,
            if self.goal != Goal::Pair || !self.radio {
                Skipped
            } else if !self.request {
                Inconclusive
            } else if self.submitted && self.enrollment.verified() && self.first.is_some() {
                Pass
            } else {
                missing
            },
        ));
        // Queue acceptance is not delivery. Some drivers never return
        // TX status, but later protocol traffic can still prove delivery.
        checks.push((
            Step::Transmission,
            if !self.radio || self.goal == Goal::Radio || !self.request && self.associations == 0 {
                Skipped
            } else if self.ack > 0 || self.hello || self.first.is_some() {
                Pass
            } else if self.negative > 0 {
                missing
            } else {
                Inconclusive
            },
        ));
        let mut reached = self.radio && self.goal != Goal::Radio;
        let discovered = self.seen.contains(&self.discovery_step);
        // Older reports can lack counters, and a live trial can end before
        // their summary. Require affirmative evidence from this association.
        let protected_rx = discovered
            || self.timeline.fresh.is_some()
            || self
                .protected
                .is_some_and(|(_, counters)| counters.fresh > 0);
        for (step, ok) in [
            (
                Step::Association,
                self.associations > 0 && (self.polls > 0 || self.hello),
            ),
            (Step::Hello, self.hello),
            (Step::Metadata, self.seen.contains(&Step::Metadata)),
            (Step::Authentication, self.installed),
            (Step::Encryption, self.reply_submitted),
            (self.discovery_step, discovered),
            (Step::Input, self.first.is_some() && self.reports > 0),
        ] {
            checks.push((
                step,
                if !reached {
                    Skipped
                } else if step == Step::Encryption && ok && !protected_rx {
                    // Confirmed records a local submission. Even its TX
                    // ACK does not prove the pad switched to encryption.
                    Inconclusive
                } else if ok {
                    Pass
                } else if step == Step::Association && self.associations == 0 && !self.request {
                    Inconclusive
                } else {
                    missing
                },
            ));
            reached &= ok;
        }
        if self.first.is_some() && !self.measured_motion {
            for step in [Step::Motion, Step::Idle, Step::Resume] {
                let observed = self.seen.contains(&step);
                checks.push((
                    step,
                    if !reached {
                        Skipped
                    } else if observed {
                        Pass
                    } else {
                        Inconclusive
                    },
                ));
                reached &= observed;
            }
        }
        checks.push((
            Step::Coexistence,
            if !self.config.is_some_and(|c| c.shared) {
                Skipped
            } else if cause == End::Stalled || self.changed {
                Fail
            } else if self.station_rx.is_some_and(|n| n > 0) && cause == End::Done {
                Pass
            } else {
                Inconclusive
            },
        ));
        checks
    }

    pub fn result(&self, now: u64, cause: End) -> ResultSummary {
        let elapsed_ms = now.saturating_sub(self.start) / 1000;
        ResultSummary {
            grade: self.grade(cause),
            pairing: (self.goal == Goal::Pair && self.radio)
                .then(|| self.enrollment.report(self, cause)),
            checks: self.checks(cause),
            association_to_input_ms: self
                .first
                .zip(self.associated)
                .map(|(first, associated)| first.saturating_sub(associated) / 1000),
            pairing_to_association_ms: self.paired_ms,
            last_failure: self.last_failure,
            step: self.stage,
            elapsed_ms,
            first_input_ms: self.first.map(|t| t.saturating_sub(self.start) / 1000),
            reports: self.reports,
            polls: self.polls,
            associations: self.associations,
            ack_reports: self.ack,
            negative_reports: self.negative,
            active: self.active,
        }
    }

    pub(super) fn input_ms(&self) -> u32 {
        self.first.zip(self.associated).map_or(0, |(end, start)| {
            (end.saturating_sub(start) / 1000).min(u64::from(u32::MAX)) as u32
        })
    }

    pub(super) fn progress(&self) -> u8 {
        if self.first.is_some() {
            6
        } else if self.installed {
            5
        } else if self.hello {
            4
        } else if self.polls > 0 {
            3
        } else if self.associations > 0 {
            2
        } else {
            u8::from(self.request)
        }
    }

    pub(super) fn station_receiving(&self) -> bool {
        !self.changed && !self.uncertain && self.station_rx.is_some_and(|count| count > 0)
    }

    pub(super) fn association_refused(&self) -> bool {
        self.associations > 0 && self.refused.is_some()
    }

    pub(super) fn retryable_error(&self, error: &io::Error) -> bool {
        interface::rejection(error).is_some()
            || self
                .refused
                .is_some_and(|errno| error.raw_os_error() == Some(errno))
    }

    pub fn last_failure_is_terminal(&self) -> bool {
        self.lost
            || self.enrollment.terminal()
            || self.changed
            || matches!(
                self.last_failure,
                Some(Reason::AuthenticationFailed | Reason::LinuxInput | Reason::MetadataRejected)
            )
    }

    // An idle USB station can block delivery even though the AP started.
    // Only compare topology here. Zero polls say nothing about the rate.
    fn dedicated_no_polls(&self) -> bool {
        self.config.is_some_and(|c| !c.shared)
            && self.association_replied
            && self.polls == 0
            && !self.hello
            && !self.installed
    }

    // The same stop conditions apply to pending comparisons and replay.
    pub(super) fn inconclusive_delivery(&self) -> bool {
        self.uncertain
            || (self.radio
                && self.associations == 0
                && (!self.request
                    || (!self.submitted && self.refused.is_none())
                    || self.enrollment.delivery_unknown()))
            || (self.seen.contains(&Step::Authentication) && !self.installed)
            || (self.associations > 0
                && !self.hello
                && !self.installed
                && !self.sustained_polls
                && !self.dedicated_no_polls()
                && self.refused.is_none()
                && !self.enrollment.missed_both())
    }

    // Ordered, bounded comparisons. Do not start another radio after a
    // reception stall, lost station, cancellation or unresolved approval.
    pub fn comparisons(&self, cause: End, caps: Selection) -> Vec<Variant> {
        use Variant::*;
        if !matches!(
            cause,
            End::Timeout | End::Disconnected | End::Done | End::Error
        ) || (cause == End::Done && !self.unstable)
            || self.last_failure_is_terminal()
        {
            return vec![];
        }
        let Some(plan) = self.config else {
            return vec![];
        };
        if caps.receiver {
            // Receiver trials keep the production delivery and station policy.
            return if self.radio && self.variant == Baseline {
                vec![OtherBand]
            } else {
                vec![]
            };
        }
        let adaptive = caps.adaptive_setup;
        if adaptive && self.inconclusive_delivery() {
            return vec![];
        }
        let mut tests = Vec::new();
        if adaptive && !plan.shared && self.dedicated_no_polls() && self.refused.is_none() {
            if plan.up {
                tests.push(StationDown);
            }
            tests.extend([OtherRole, OtherBand]);
            return tests;
        }
        if !self.radio {
            if (plan.shared || adaptive)
                && !caps.require_go
                && matches!(
                    self.stage,
                    Step::CreateAp
                        | Step::CreateMonitor
                        | Step::StartAp
                        | Step::Bind
                        | Step::Beacon
                )
            {
                tests.push(OtherRole);
            }
        } else if adaptive && self.association_refused() {
            // A rejected association response precedes any data rate choice.
            if !caps.require_go {
                tests.push(OtherRole);
            }
        } else if self.goal == Goal::Pair
            && (self.associations == 0
                || (caps.retry_missed_pairing && !self.hello && self.enrollment.missed_both()))
        {
            // Compare the new synchronous setup with the previous timing
            // while keeping the monitor retry and late station available.
            if plan.prepare_first_pairing && self.enrollment.station_attempted_at_sync {
                tests.push(DeferredStation);
            } else if adaptive
                && !plan.prepare_first_pairing
                && plan.temporary_station
                && self.enrollment.missed_both()
                && !self.enrollment.station_attempted_at_sync
            {
                tests.push(EarlyStation);
            }
            if self.request && plan.monitor_retry {
                tests.push(MonitorFirst);
                tests.push(ApOnly);
            }
            if self.request && plan.temporary_station {
                tests.push(NoStation);
            }
            if plan.shared && !caps.require_go {
                tests.push(OtherRole);
            }
        } else if self.unstable || cause == End::Disconnected && self.first.is_some() {
            if plan.shared && !caps.require_go {
                tests.push(OtherRole);
            }
        } else if self.associations != 0 && !self.installed {
            if plan.driver_uapsd {
                tests.extend([HostDelivery, FixedRate]);
            } else {
                tests.push(if plan.driver_rate {
                    FixedRate
                } else {
                    DriverRate
                });
                if caps.can_test_uapsd {
                    tests.push(DriverUapsd);
                }
            }
        }
        if !plan.shared
            && plan.up
            && !self.hello
            && !self.installed
            && (!self.radio || self.associations != 0)
        {
            tests.insert(0, StationDown);
        }
        if !plan.shared {
            if adaptive && self.stage == Step::StartAp {
                tests.insert(0, OtherBand);
            } else {
                tests.push(OtherBand);
            }
        }
        if adaptive {
            // A role can beacon correctly but fail to deliver controller
            // traffic. Test it only after evidence from actual setup.
            if !tests.is_empty()
                && !caps.require_go
                && !self.installed
                && (self.hello || self.sustained_polls)
                && !tests.contains(&OtherRole)
            {
                tests.push(OtherRole);
            }
            // The runner deduplicates complete configurations, so a rate
            // attempted on the original role can still be tried on another.
            return tests;
        }
        // A comparison can itself fail. Do not schedule a different
        // variant that would recreate the original rate and delivery.
        tests.retain(|v| match v {
            HostDelivery => caps.driver_uapsd || !caps.driver_rate,
            DriverRate => !caps.driver_rate,
            FixedRate => caps.driver_rate,
            DriverUapsd => !caps.driver_uapsd,
            _ => true,
        });
        tests
    }
}
