//! Bounded alternatives for ordinary computer Wi-Fi cards. A live peer
//! owns its delivery policy. Only another association can replace it.
use super::{ControllerDelivery, Mac, Mode, RadioPolicy, hardware};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod cache;
pub(super) use cache::Cache;

// Leave measured monitor layouts and driver-specific delivery defaults
// alone, including the receiver, MT7922 and the Intel 43f0.
pub(super) fn eligible(mode: Mode, policy: RadioPolicy) -> bool {
    !matches!(mode, Mode::Receiver { .. })
        && policy.monitor == hardware::MonitorLayout::Extended
        && policy.delivery == ControllerDelivery::HostManaged
        && !policy.driver_rate
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Tx {
    #[default]
    Fixed,
    DriverRate,
    Uapsd,
}

impl Tx {
    pub(super) fn delivery(self) -> ControllerDelivery {
        match self {
            Self::Uapsd => ControllerDelivery::DriverUapsd,
            Self::Fixed | Self::DriverRate => ControllerDelivery::HostManaged,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reply {
    #[default]
    Ap,
    Monitor,
    Prepared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub go: bool,
    pub channel: u8,
    pub down: bool,
    pub tx: Tx,
    pub reply: Reply,
}

impl Profile {
    pub(super) fn same_radio(self, other: Self) -> bool {
        self.go == other.go && self.channel == other.channel && self.down == other.down
    }
}

#[derive(Clone, Copy)]
pub(super) struct Observation {
    pub peer: Mac,
    pub profile: Profile,
    pub reply_confirmed: bool,
}

#[derive(Default)]
enum PollTrial {
    #[default]
    Idle,
    StalledOnce,
    Compare,
}

#[derive(Default)]
struct Trial {
    next: Option<Tx>,
    failed: [bool; 3],
    exhausted: bool,
    polling: PollTrial,
    reply: Option<Reply>,
}

pub(super) struct Adaptive {
    mode: Mode,
    uapsd: bool,
    go: bool,
    down: bool,
    preferred: Vec<(Mac, Profile)>,
    pub cacheable: bool,
    trials: BTreeMap<(Mac, u8), Trial>,
}

impl Adaptive {
    pub(super) fn new(
        mode: Mode,
        caps: hardware::TxCapabilities,
        go: bool,
        down: bool,
        preferred: impl IntoIterator<Item = (Mac, Profile)>,
    ) -> Self {
        let uapsd = caps.new_station && caps.ap_uapsd;
        Self {
            mode,
            uapsd,
            go,
            down,
            cacheable: true,
            preferred: preferred
                .into_iter()
                .filter(|(_, p)| p.go == go && p.down == down && (p.tx != Tx::Uapsd || uapsd))
                .collect(),
            trials: BTreeMap::new(),
        }
    }

    fn preferred(&self, peer: Mac, channel: u8) -> Option<Profile> {
        self.preferred
            .iter()
            .copied()
            .find_map(|(mac, p)| (mac == peer && p.channel == channel).then_some(p))
    }

    pub(super) fn reply(&self, peer: Mac, channel: u8) -> Reply {
        self.trials
            .get(&(peer, channel))
            .and_then(|t| t.reply)
            .or_else(|| self.preferred(peer, channel).map(|p| p.reply))
            .unwrap_or_default()
    }

    fn trial(&mut self, peer: Mac, channel: u8) -> &mut Trial {
        // At most one retry history per slot's worth of controllers.
        if self.trials.len() >= usize::from(super::super::MAX_SLOTS)
            && !self.trials.contains_key(&(peer, channel))
        {
            self.trials.pop_first();
        }
        self.trials.entry((peer, channel)).or_default()
    }

    pub(super) fn select(&self, peer: Mac, channel: u8) -> Tx {
        self.trials
            .get(&(peer, channel))
            .and_then(|t| {
                t.next
                    .or_else(|| matches!(t.polling, PollTrial::Compare).then_some(Tx::DriverRate))
            })
            .or_else(|| self.preferred(peer, channel).map(|p| p.tx))
            .unwrap_or_default()
    }

    pub(super) fn cancel_poll_trial(&mut self, peer: Mac, channel: u8) {
        if let Some(trial) = self.trials.get_mut(&(peer, channel)) {
            trial.polling = PollTrial::Idle;
        }
    }

    // A fresh association is the earliest safe point to try driver rates
    // from the first poll. Never change delivery for a live controller.
    pub(super) fn finish_poll_trial(&mut self, peer: &super::Peer, channel: u8) -> Option<Tx> {
        if self.mode != Mode::Share || !self.cacheable || peer.key.is_some() {
            return None;
        }
        let no_setup = peer.last_setup_seq.iter().all(Option::is_none);
        let stalled = peer.before_hello.is_some_and(|(start, count)| {
            super::peer::poll_stall(peer.last_seen.saturating_duration_since(start), count)
        }) && no_setup
            && !peer.shutdown_pending();
        if let Some(trial) = self.trials.get_mut(&(peer.mac, channel)) {
            if matches!(trial.polling, PollTrial::Compare) {
                // Only one comparison. A successful Hello or an Identify
                // timeout now belongs to the normal discovery policy.
                trial.polling = PollTrial::Idle;
                if no_setup {
                    trial.next = Some(Tx::Fixed);
                    return trial.next;
                }
            }
            if !stalled {
                trial.polling = PollTrial::Idle;
            }
        }
        if !stalled || peer.tx != Some(Tx::Fixed) {
            return None;
        }
        let trial = self.trial(peer.mac, channel);
        if trial.next.is_some() || trial.exhausted {
            return None;
        }
        if matches!(trial.polling, PollTrial::Idle) {
            trial.polling = PollTrial::StalledOnce;
            return None;
        }
        trial.polling = PollTrial::Compare;
        session_info!(
            "Repeated polling without Hello. Trying driver rates on the next association."
        );
        Some(Tx::DriverRate)
    }

    // Only a pre-key Identify timeout counts. A missing TX status, a
    // security failure or a normal disconnect says nothing about delivery.
    pub(super) fn timeout(&mut self, peer: Mac, channel: u8, current: Tx) -> bool {
        let uapsd = self.uapsd;
        let trial = self.trial(peer, channel);
        if trial.exhausted {
            return false;
        }
        // When the driver refuses the next rate, the peer can submit
        // Identify only at a rate that already timed out. Retrying the
        // rejected setting indefinitely would prevent the next alternative.
        if trial.failed[current as usize]
            && let Some(requested) = trial.next
        {
            trial.failed[requested as usize] = true;
        }
        trial.failed[current as usize] = true;
        let next = [Tx::Fixed, Tx::DriverRate, Tx::Uapsd]
            .into_iter()
            .find(|&tx| !trial.failed[tx as usize] && (tx != Tx::Uapsd || uapsd));
        trial.next = Some(next.unwrap_or_default());
        trial.exhausted = next.is_none();
        if let Some(tx) = next {
            let description = match tx {
                Tx::Fixed => "host delivery with requested rates",
                Tx::DriverRate => "host delivery with driver-selected rates",
                Tx::Uapsd => "driver-managed U-APSD",
            };
            session_info!(
                "Wi-Fi Identify timed out. Trying {description} on the next association."
            );
        }
        next.is_none() && self.mode == Mode::Dedicated(None)
    }

    pub(super) fn station_refused(&mut self, peer: Mac, channel: u8) -> Tx {
        let trial = self.trial(peer, channel);
        trial.failed[Tx::Uapsd as usize] = true;
        let fallback = if trial.failed[Tx::DriverRate as usize] {
            Tx::Fixed
        } else {
            Tx::DriverRate
        };
        trial.next = Some(fallback);
        fallback
    }

    pub(super) fn silent_uapsd(&mut self, peer: Mac, channel: u8) {
        // No Hello and no trigger. Return to the baseline on a new
        // association without treating missing traffic as a rate failure.
        self.trial(peer, channel).next = Some(Tx::Fixed);
    }

    pub(super) fn handoff(&mut self) {
        self.preferred.clear();
        self.trials.clear();
        self.cacheable = false;
    }

    pub(super) fn success(
        &mut self,
        peer: Mac,
        channel: u8,
        tx: Tx,
        confirmed: Option<Reply>,
    ) -> Observation {
        let reply = confirmed.unwrap_or_else(|| self.reply(peer, channel));
        let profile = Profile {
            go: self.go,
            channel,
            down: self.down,
            tx,
            reply,
        };
        // Retain the successful choice for this peer on a reconnect.
        // A second controller still starts with the card defaults.
        *self.trial(peer, channel) = Trial {
            next: Some(tx),
            reply: Some(reply),
            ..Trial::default()
        };
        Observation {
            peer,
            profile,
            reply_confirmed: confirmed.is_some(),
        }
    }
}
