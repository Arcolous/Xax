//! Bounded alternatives for ordinary computer Wi-Fi cards. A live peer
//! owns its delivery policy. Only another association can replace it.
use super::{ControllerDelivery, Mac, Mode, RadioPolicy, calibration::Play, hardware};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Instant};

mod cache;
pub(super) use cache::{Cache, radio_fingerprint};

// Hardware restrictions are independent of the initial delivery choice.
// No capability, cache entry or diagnostic may opt a receiver into card trials.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct Permissions {
    pub role: bool,
    pub channel: bool,
    pub station: bool,
    pub pairing: bool,
    pub delivery: bool,
    pub learn: bool,
    pub timing: bool,
}

impl Permissions {
    pub const PINNED: Self = Self {
        role: false,
        channel: false,
        station: false,
        pairing: false,
        delivery: false,
        learn: false,
        timing: false,
    };
    pub const CARD: Self = Self {
        role: true,
        channel: true,
        station: true,
        pairing: true,
        delivery: true,
        learn: true,
        timing: true,
    };

    pub fn for_mode(mut self, mode: Mode) -> Self {
        if matches!(mode, Mode::Receiver { .. }) {
            return Self::PINNED;
        }
        self.channel &= mode == Mode::Dedicated(None);
        self.station &= matches!(mode, Mode::Dedicated(_));
        self
    }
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
    #[serde(default)]
    pub play: Play,
    pub reply: Reply,
}

impl Profile {
    pub(super) fn same_radio(self, other: Self) -> bool {
        self.go == other.go && self.channel == other.channel && self.down == other.down
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Outcome {
    // Milliseconds from association to verified input, excluding user prompts.
    Input(u32),
    Quality(bool),
    Failed,
}

#[derive(Clone, Copy)]
pub(super) struct Observation {
    pub enrolled_at: Option<std::time::SystemTime>,
    pub outcome: Outcome,
    pub peer: Mac,
    pub profile: Profile,
    pub reply_confirmed: bool,
}

#[derive(Default)]
enum PollTrial {
    #[default]
    Idle,
    StalledOnce,
    Compare {
        original: Tx,
        alternate: Tx,
    },
}

#[derive(Default)]
struct Trial {
    next: Option<Tx>,
    failed: [bool; 3],
    exhausted: bool,
    polling: PollTrial,
    compared: bool,
    reply: Option<Reply>,
}

// Reuse the same five-second health windows and local delay exclusions
// as channel selection. Never treat an idle controller as packet loss.
pub(super) fn quality(client: &crate::session::Client, channel: u8) -> Option<bool> {
    let mut windows = client
        .history
        .health
        .iter()
        .take_while(|(at, w)| {
            *at >= client.last_association
                && channel == w.channel
                && w.window_ms >= 5000
                && w.max_driver_delay_us.is_none_or(|d| d < 10_000)
                && w.wake_hz.is_some_and(|n| n > 0.)
                && w.max_wake_interval_us.is_some()
        })
        .map(|(_, w)| crate::session::channels::stalled(w));
    match (windows.next()?, windows.next()?) {
        (true, true) => Some(false),
        (false, false) if !windows.next()? => Some(true),
        _ => None,
    }
}

pub(super) struct Adaptive {
    uapsd: bool,
    pub initial: Tx,
    pub permissions: Permissions,
    go: bool,
    down: bool,
    preferred: Vec<(Mac, Profile)>,
    pub cacheable: bool,
    cooling: Vec<(Mac, Profile, Instant)>,
    pub feedback: Vec<Observation>,
    trials: BTreeMap<(Mac, u8), Trial>,
}

impl Adaptive {
    #[cfg(test)]
    pub(super) fn new(
        mode: Mode,
        caps: hardware::TxCapabilities,
        go: bool,
        down: bool,
        preferred: impl IntoIterator<Item = (Mac, Profile)>,
    ) -> Self {
        Self::for_card(mode, RadioPolicy::CARD, caps, go, down, preferred)
    }

    pub(super) fn for_card(
        mode: Mode,
        policy: RadioPolicy,
        caps: hardware::TxCapabilities,
        go: bool,
        down: bool,
        preferred: impl IntoIterator<Item = (Mac, Profile)>,
    ) -> Self {
        let uapsd = caps.new_station && caps.ap_uapsd;
        Self {
            uapsd,
            initial: match policy.delivery {
                ControllerDelivery::DriverUapsd if uapsd => Tx::Uapsd,
                _ if policy.driver_rate => Tx::DriverRate,
                _ => Tx::Fixed,
            },
            permissions: policy.adapt.for_mode(mode),
            go,
            down,
            cacheable: true,
            cooling: Vec::new(),
            feedback: Vec::new(),
            preferred: preferred
                .into_iter()
                .filter(|(_, p)| p.go == go && p.down == down && (p.tx != Tx::Uapsd || uapsd))
                .collect(),
            trials: BTreeMap::new(),
        }
    }

    pub(super) fn with_cooling(mut self, cooling: Vec<(Mac, Profile, Instant)>) -> Self {
        self.cooling = cooling
            .into_iter()
            .filter(|(_, p, _)| p.go == self.go && p.down == self.down)
            .collect();
        self
    }

    // No hashing or I/O on the input thread. Only the watcher persists
    // feedback for a still-paired pad and the original startup context.
    pub fn observe(&mut self, peer: Mac, channel: u8, tx: Tx, play: Play, outcome: Outcome) {
        if self.permissions.learn
            && self.cacheable
            && self.feedback.len() < usize::from(super::super::MAX_SLOTS)
        {
            let profile = Profile {
                go: self.go,
                down: self.down,
                channel,
                tx,
                play,
                reply: Reply::Ap,
            };
            self.feedback.push(Observation {
                enrolled_at: None,
                peer,
                profile,
                outcome,
                reply_confirmed: false,
            });
        }
    }

    fn preferred(&self, peer: Mac, channel: u8) -> Option<Profile> {
        self.preferred
            .iter()
            .copied()
            .find_map(|(mac, p)| (mac == peer && p.channel == channel).then_some(p))
    }

    pub fn play(&self, peer: Mac, channel: u8, tx: Tx) -> Play {
        self.preferred(peer, channel)
            .filter(|p| self.permissions.timing && p.tx == tx && p.play.valid(tx))
            .map(|p| p.play)
            .unwrap_or_default()
    }

    pub(super) fn reply(&self, peer: Mac, channel: u8) -> Reply {
        if !self.permissions.pairing {
            return Reply::Ap;
        }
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
        if !self.permissions.delivery {
            return self.initial;
        }
        self.trials
            .get(&(peer, channel))
            .and_then(|t| match t.polling {
                PollTrial::Compare { alternate, .. } => Some(alternate),
                _ => t.next,
            })
            .or_else(|| self.preferred(peer, channel).map(|p| p.tx))
            .unwrap_or_else(|| {
                // A negative observation can only reorder ordinary defaults.
                // Never enable U-APSD based solely on failed transmissions.
                [self.initial, Tx::DriverRate, Tx::Fixed]
                    .into_iter()
                    .find(|tx| {
                        !self.cooling.iter().any(|(mac, p, until)| {
                            *mac == peer
                                && p.channel == channel
                                && p.tx == *tx
                                && Instant::now() < *until
                        })
                    })
                    .unwrap_or(self.initial)
            })
    }

    pub(super) fn cancel_poll_trial(&mut self, peer: Mac, channel: u8) {
        if let Some(trial) = self.trials.get_mut(&(peer, channel)) {
            trial.polling = PollTrial::Idle;
        }
    }

    // Compare one variable on a new association. Switching from U-APSD
    // keeps driver rates. Do not install a station mid-association.
    pub(super) fn finish_poll_trial(&mut self, peer: &super::Peer, channel: u8) -> Option<Tx> {
        // A handoff disables writes under the old startup profile, but
        // a fresh saved association can still compare delivery locally.
        if !self.permissions.delivery || peer.key.is_some() {
            return None;
        }
        let current = peer.tx?;
        let no_setup = peer.last_setup_seq.iter().all(Option::is_none);
        let stalled = peer.before_hello.is_some_and(|(start, count)| {
            super::peer::poll_stall(peer.last_seen.saturating_duration_since(start), count)
        }) && no_setup
            && !peer.shutdown_pending();
        if let Some(trial) = self.trials.get_mut(&(peer.mac, channel)) {
            if let PollTrial::Compare { original, .. } = trial.polling {
                trial.polling = PollTrial::Idle;
                if no_setup {
                    trial.next = Some(original);
                    // A return to driver queues requires a new station. A
                    // repeat on the current slot keeps host delivery until
                    // teardown, even if the controller keeps re-associating.
                    return (original != Tx::Uapsd).then_some(original);
                }
            }
            if !stalled {
                trial.polling = PollTrial::Idle;
            }
        }
        if !stalled {
            return None;
        }
        self.observe(
            peer.mac,
            channel,
            current,
            self.play(peer.mac, channel, current),
            Outcome::Failed,
        );
        let trial = self.trial(peer.mac, channel);
        if trial.compared || (trial.next.is_some() && trial.reply.is_none()) || trial.exhausted {
            return None;
        }
        if matches!(trial.polling, PollTrial::Idle) {
            trial.polling = PollTrial::StalledOnce;
            return None;
        }
        let alternate = match current {
            Tx::Fixed | Tx::Uapsd => Tx::DriverRate,
            Tx::DriverRate => Tx::Fixed,
        };
        trial.compared = true;
        trial.polling = PollTrial::Compare {
            original: current,
            alternate,
        };
        session_info!(
            "Repeated polling without Hello. Trying {alternate:?} on the next association."
        );
        Some(alternate)
    }

    // Only a pre-key Identify timeout counts. A missing TX status, a
    // security failure or a normal disconnect says nothing about delivery.
    pub(super) fn timeout(&mut self, peer: Mac, channel: u8, current: Tx) -> bool {
        self.observe(
            peer,
            channel,
            current,
            self.play(peer, channel, current),
            Outcome::Failed,
        );
        let uapsd = self.uapsd;
        let initial = self.initial;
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
        let next = if initial == Tx::Uapsd {
            [Tx::DriverRate, Tx::Fixed, Tx::Uapsd]
        } else {
            [Tx::Fixed, Tx::DriverRate, Tx::Uapsd]
        }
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
        next.is_none() && self.permissions.channel
    }

    pub(super) fn station_refused(&mut self, peer: Mac, channel: u8) -> Tx {
        self.observe(peer, channel, Tx::Uapsd, Play::default(), Outcome::Failed);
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
        self.trial(peer, channel).next = Some(if self.initial == Tx::Uapsd {
            Tx::DriverRate
        } else {
            Tx::Fixed
        });
    }

    pub(super) fn forget(&mut self, peer: Mac) {
        self.cooling.retain(|(mac, ..)| *mac != peer);
        self.feedback.retain(|o| o.peer != peer);
        self.preferred.retain(|(mac, _)| *mac != peer);
        self.trials.retain(|(mac, _), _| *mac != peer);
    }

    pub(super) fn handoff(&mut self) {
        self.cooling.clear();
        self.feedback.clear();
        self.preferred.clear();
        self.trials.clear();
        self.cacheable = false;
    }

    pub(super) fn success(
        &mut self,
        peer: Mac,
        channel: u8,
        tx: Tx,
        play: Play,
        confirmed: Option<Reply>,
        input_ms: u32,
    ) -> Observation {
        let reply = confirmed.unwrap_or_else(|| self.reply(peer, channel));
        let profile = Profile {
            go: self.go,
            channel,
            down: self.down,
            tx,
            play,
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
            enrolled_at: None,
            outcome: Outcome::Input(input_ms),
            peer,
            profile,
            reply_confirmed: confirmed.is_some(),
        }
    }
}
