// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Diagnose the first invitation without copying a controller address, a
//! credential or an approval request into the submission.
use super::{evidence::*, *};
use crate::status::PairingFeedback;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in crate::session) enum Milestone {
    Open,
    Probe,
    PowerOn,
    PreviouslySaved,
    NewToProfile,
    StationPrepared,
    StationUnavailable,
    RestartRequested,
    ResyncRequested,
    Invited,
    AssociationReply,
    ApprovalRequired,
    Denied,
    CredentialRejected,
    SaveFailed,
    Saved,
    AlreadySaved,
    Verified,
    TimedOut,
    Cancelled,
    Failed,
}

pub(in crate::session) fn milestone(state: Milestone) {
    mark(Evidence::Enrollment { state, errno: None });
}

pub(in crate::session) fn save_failed(error: &io::Error) {
    mark(Evidence::Enrollment {
        state: Milestone::SaveFailed,
        errno: error.raw_os_error(),
    });
}

pub(in crate::session) fn pairing_finished(feedback: &PairingFeedback) {
    milestone(match feedback {
        PairingFeedback::Denied => Milestone::Denied,
        PairingFeedback::Paired { .. } => Milestone::Verified,
        PairingFeedback::TimedOut => Milestone::TimedOut,
        PairingFeedback::Cancelled => Milestone::Cancelled,
        PairingFeedback::Failed => Milestone::Failed,
        _ => return,
    });
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in crate::session::wifi) enum Finding {
    WindowNotOpened,
    NoSyncRequest,
    DiscoveryOnly,
    NoReplySubmitted,
    ReplyNotAcknowledged,
    DeliveryUnknown,
    NoAssociationAfterAck,
    AssociationReplyFailed,
    NoPoll,
    NoHello,
    NoResync,
    NoMetadata,
    AuthenticationIncomplete,
    CredentialRejected,
    SaveFailed,
    ApprovalRequired,
    Denied,
    NoEncryptionConfirmation,
    NoProtectedMetadata,
    NoProtectedCapabilities,
    NoInput,
    Verified,
    Incomplete,
}

impl Finding {
    pub fn explain(self) -> &'static str {
        use Finding::*;
        match self {
            WindowNotOpened => "Xax could not open the pairing window.",
            NoSyncRequest => {
                "No sync request reached Xax. Keep the pad nearby and hold sync until it flashes rapidly."
            }
            DiscoveryOnly => {
                "Xax saw discovery traffic but no sync request. Turn the pad on normally, then hold sync until rapid flashing."
            }
            NoReplySubmitted => {
                "Xax saw a sync request but could not confirm submission of a pairing reply."
            }
            ReplyNotAcknowledged => {
                "The radio reported missed pairing replies and no association followed."
            }
            DeliveryUnknown => {
                "Xax submitted a pairing reply. No delivery status or association followed."
            }
            NoAssociationAfterAck => {
                "The driver reported an ACK for a pairing reply. No association followed."
            }
            AssociationReplyFailed => {
                "An association request arrived but Xax could not submit the response."
            }
            NoPoll => "After the association reply Xax received no controller polls or Hello.",
            NoHello => "The controller polled but Xax received no Hello.",
            NoResync => "Setup stopped before Hello. No new sync request arrived during recovery.",
            NoMetadata => "Xax received Hello but device identification did not complete.",
            AuthenticationIncomplete => {
                "Controller authentication or key installation did not complete."
            }
            CredentialRejected => "Xax could not authorize the controller credential.",
            SaveFailed => {
                "Xax could not finish saving the pairing. Check the profile directory and free space."
            }
            ApprovalRequired => "The device needed explicit approval. No approval was recorded.",
            Denied => "Device approval was declined. No new pairing was saved.",
            NoEncryptionConfirmation => {
                "Xax installed the link key. No successful encryption reply submission was recorded."
            }
            NoProtectedMetadata => {
                "Xax submitted the encryption reply. Protected device identification did not complete."
            }
            NoProtectedCapabilities => {
                "Xax did not receive a valid encrypted Get Capabilities reply."
            }
            NoInput => "Xax did not receive usable encrypted input after identification.",
            Verified => "Pairing completed and Xax verified encrypted input.",
            Incomplete => "Pairing evidence is incomplete.",
        }
    }
}

#[derive(PartialEq)]
enum Resync {
    WaitingForSync,
    WaitingForAssociation,
    Associated,
}

#[derive(Default)]
pub(super) struct Trace {
    states: Vec<Milestone>,
    opened: Option<u64>,
    resync: Option<Resync>,
    requests: u32,
    submitted: u32,
    acknowledged: u32,
    negative: u32,
    first_sync: Option<u64>,
    first_reply_us: Option<u64>,
    pub first_route: Option<Route>,
    pub station_attempted_at_sync: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(in crate::session::wifi) struct Report {
    pub finding: Finding,
    pub requests: u32,
    pub submitted: u32,
    pub acknowledged: u32,
    pub negative: u32,
    pub first_reply_us: Option<u64>,
    pub saved: bool,
    pub restart_requested: bool,
}

impl Trace {
    pub fn observe(&mut self, us: u64, event: &Evidence) {
        match event {
            Evidence::Enrollment { state, .. } if !self.has(*state) => {
                self.states.push(*state);
                if *state == Milestone::Open {
                    self.opened = Some(us);
                }
                if *state == Milestone::ResyncRequested {
                    // A fresh request can itself hit a busy AP, leaving
                    // the last submission available for another sync.
                    self.resync = Some(Resync::WaitingForSync);
                }
                if matches!(
                    state,
                    Milestone::StationPrepared | Milestone::StationUnavailable
                ) && self.first_sync.is_some()
                    && self.submitted == 0
                {
                    self.station_attempted_at_sync = true;
                }
            }
            Evidence::Resync { trigger, .. } => {
                self.resync = Some(if *trigger == pairing::ResyncTrigger::FreshRequest {
                    Resync::WaitingForAssociation
                } else {
                    Resync::WaitingForSync
                });
                self.states.retain(|s| *s != Milestone::AssociationReply);
            }
            Evidence::Step {
                step: Step::Association,
            } if self.resync.is_some() => self.resync = Some(Resync::Associated),
            Evidence::Request { .. } => {
                if self.resync == Some(Resync::WaitingForSync) {
                    self.resync = Some(Resync::WaitingForAssociation);
                }
                self.requests += 1;
                self.first_sync.get_or_insert(us);
            }
            Evidence::Submitted {
                accepted: true,
                route,
            } => {
                self.submitted += 1;
                self.first_route.get_or_insert(*route);
                if let Some(at) = self.first_sync {
                    self.first_reply_us.get_or_insert(us.saturating_sub(at));
                }
            }
            Evidence::Status {
                reply: ReplyKind::Pairing,
                ack,
                ..
            } => {
                if *ack {
                    self.acknowledged += 1
                } else {
                    self.negative += 1
                }
            }
            _ => (),
        }
    }

    fn has(&self, state: Milestone) -> bool {
        self.states.contains(&state)
    }

    pub(super) fn delivery_unknown(&self) -> bool {
        self.submitted > 0 && self.acknowledged == 0 && self.negative < self.submitted
    }

    pub(super) fn confirmed_reply(&self) -> Option<adaptive::Reply> {
        if !self.verified() || self.submitted != 1 || self.acknowledged != 1 || self.negative != 0 {
            return None;
        }
        Some(match self.first_route? {
            Route::Ap => adaptive::Reply::Ap,
            Route::TemporaryStation => adaptive::Reply::Prepared,
            Route::Monitor => adaptive::Reply::Monitor,
        })
    }

    pub fn missed_both(&self) -> bool {
        self.submitted == 2 && self.negative == 2 && self.acknowledged == 0
    }

    pub fn could_resync(&self, us: u64) -> bool {
        self.missed_both()
            && self.resync.is_none()
            && self
                .opened
                .is_some_and(|at| us.saturating_sub(at) < 60_000_000)
    }

    pub fn previously_saved(&self) -> bool {
        self.has(Milestone::PreviouslySaved)
    }

    pub fn recovering(&self) -> bool {
        self.resync.is_some()
    }

    pub fn new_to_profile(&self) -> bool {
        self.has(Milestone::NewToProfile)
    }

    pub fn authorized(&self) -> bool {
        self.has(Milestone::Saved) || self.has(Milestone::AlreadySaved)
    }

    pub fn verified(&self) -> bool {
        self.has(Milestone::Verified) && self.authorized()
    }

    pub fn terminal(&self) -> bool {
        [
            Milestone::Denied,
            Milestone::CredentialRejected,
            Milestone::SaveFailed,
            Milestone::Cancelled,
        ]
        .into_iter()
        .any(|s| self.has(s))
            || self.has(Milestone::ApprovalRequired) && !self.has(Milestone::Saved)
    }

    fn finding(&self, a: &Assessment, end: End) -> Finding {
        use Finding::*;
        use Milestone as M;
        if a.lost
            || matches!(
                end,
                End::Ineligible | End::Interrupted | End::Changed | End::Stalled
            )
        {
            return Incomplete;
        }
        if self.has(M::SaveFailed) {
            return SaveFailed;
        }
        if self.has(M::CredentialRejected) {
            return CredentialRejected;
        }
        if self.has(M::Denied) {
            return Denied;
        }
        if self.has(M::ApprovalRequired) && !self.has(M::Saved) {
            return ApprovalRequired;
        }
        if !self.has(M::Open) {
            return WindowNotOpened;
        }
        if self.requests == 0 {
            return if self.has(M::PowerOn) || self.has(M::Probe) {
                DiscoveryOnly
            } else {
                NoSyncRequest
            };
        }
        if self.submitted == 0 {
            return NoReplySubmitted;
        }
        if self.resync == Some(Resync::WaitingForSync) {
            return NoResync;
        }
        let awaiting = self.resync == Some(Resync::WaitingForAssociation);
        if awaiting && self.submitted == 2 {
            return NoReplySubmitted;
        }
        if a.associations == 0 || awaiting {
            return if self.acknowledged > 0 {
                NoAssociationAfterAck
            } else if self.negative > 0 && (!awaiting || self.negative == self.submitted) {
                ReplyNotAcknowledged
            } else {
                DeliveryUnknown
            };
        }
        if !a.hello {
            return if !self.has(M::AssociationReply) {
                AssociationReplyFailed
            } else if a.polls == 0 {
                NoPoll
            } else {
                NoHello
            };
        }
        if !a.seen.contains(&Step::Metadata) {
            return NoMetadata;
        }
        if !a.installed {
            return AuthenticationIncomplete;
        }
        if !a.seen.contains(&Step::Confirmed) {
            return NoEncryptionConfirmation;
        }
        if !a.seen.contains(&a.discovery_step) {
            return match a.discovery_step {
                Step::ProtectedCapabilities => NoProtectedCapabilities,
                _ => NoProtectedMetadata,
            };
        }
        if a.first.is_none() || a.reports == 0 {
            return NoInput;
        }
        if self.verified() {
            Verified
        } else {
            Incomplete
        }
    }

    pub fn report(&self, a: &Assessment, end: End) -> Report {
        Report {
            finding: self.finding(a, end),
            requests: self.requests,
            submitted: self.submitted,
            acknowledged: self.acknowledged,
            negative: self.negative,
            first_reply_us: self.first_reply_us,
            saved: self.has(Milestone::Saved),
            restart_requested: self.has(Milestone::RestartRequested),
        }
    }
}
