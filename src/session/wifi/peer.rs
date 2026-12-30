// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Per-controller command queue, sequencing and delivery on wake windows.
use super::calibration::{Meter, Play};
use super::diagnose::SetupCommand;
use super::recovery::Recovery;
use super::{
    Air, ControllerDelivery, Mac, PlaybackQueue, PlaybackRate, adaptive::Tx, ccmp, timing,
    tx_rejected, wire,
};
use crate::gip::{Delivery, SYSTEM};
use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

pub(super) struct Peer {
    pub(super) mac: Mac,
    pub(super) last_seen: Instant,
    burst_start: Option<Instant>,
    pub(super) terminator: Option<(u8, u8)>,
    pub(super) sequence: Cell<u16>,
    pub(super) polls: u32,
    pub(super) repeats: u8,
    pub(super) before_hello: Option<(Instant, u32)>,
    pub(super) last_poll: Option<(u8, u16)>,
    pub(super) last_setup_seq: [Option<u16>; 16],
    pub(super) start_sent: bool,
    pub(super) pause_retried: bool,
    pub(super) encryption_reply: Cell<EncryptionReply>,
    pub(super) defer_first_poll: Cell<bool>,
    pub(super) protected_setup: OnceCell<Box<timing::ProtectedSetup>>,
    pub(super) setup: bool,
    pub(super) rejoin: Option<super::Rejoin>,
    pub(super) more_data: bool,
    pub(super) series_default: bool,
    pub(super) setup_recovery: bool,
    pub(super) route: super::reply_station::Route,
    pub(super) learning: bool,
    pub(super) recovery: Recovery,
    pub(super) timing_context: Option<crate::status::TimingContext>,
    pub(super) noack_refused: Cell<bool>,
    wake_reply: Option<WakeReply>,
    pub(super) next_empty: Option<Instant>,
    last_empty: Option<Instant>,
    shared_rumble: Option<rumble::SharedRumble>,
    pub(super) play: Play,
    pub(super) meter: Option<Box<Meter>>,
    pub(super) delivery: ControllerDelivery,
    pub(super) tx: Option<Tx>,
    pub(super) identify_sent: Option<Tx>,
    identify_probe: Option<(u16, u8)>,
    pub(super) reported: bool,
    pub(super) rated: Option<bool>,
    pub(super) skip_empty: bool,
    awaiting_trigger: bool,
    pub(super) null: [u8; 26],
    pub(super) pending: RefCell<VecDeque<Command>>,
    pub(super) audio: Cell<crate::status::AudioDelivery>,
    audio_frame_limit: usize,
    render_once_refused: Cell<bool>,
    pub(super) setup_contention: bool,
    last_render: Option<Instant>,
    stereo: StereoPacing,
    replaced_render: Cell<Option<Instant>>,
    render_pause: Option<(Instant, Instant)>,
    pub(super) failed_accessories: Cell<u8>,
    pub(super) tx_failure: Cell<Option<&'static str>>,
    pub(super) key: Option<ccmp::Key>,
}

mod airtime;
mod rumble;
mod stereo;
use stereo::{JOIN_GUARD, NORMAL as RENDER_PERIODS, StereoPacing};

// Both deadlines, when present, belong to the same real wake. A new
// wake or a change of eligibility always cancels them together.
struct WakeReply {
    due: Instant,
    early: Option<(Instant, Instant)>,
}

impl WakeReply {
    fn at(due: Instant) -> Self {
        Self { due, early: None }
    }

    fn for_return(
        recovery: &Recovery,
        scheduled: Option<&Self>,
        now: Instant,
        gap: Duration,
    ) -> Option<Self> {
        let window = recovery.return_window(now)?;
        let due = match scheduled {
            Some(reply) => reply.due,
            None => now + recovery.fast_return_fallback(gap)?,
        };
        Some(Self {
            due,
            early: Some(window),
        })
    }
}

pub(super) fn primary_sequence(data: &[u8]) -> Option<u8> {
    match data {
        [0x20, 0, seq, len, body @ ..] if *seq != 0 && usize::from(*len) == body.len() => {
            Some(*seq)
        }
        _ => None,
    }
}

// A split paddle update can share the main report's wake. Count the
// primary once, only after delivery. Keep the stricter standalone check
// for deciding whether to defer an outgoing reply before delivery.
pub(super) fn sample_sequence(data: &[u8], client: &crate::session::Client) -> Option<u8> {
    use crate::metadata::{Paddles, SPLIT_PADDLE_BYTES};
    if let Some(seq) = primary_sequence(data) {
        return Some(seq);
    }
    let (main, extra) = data.split_last_chunk::<{ 4 + SPLIT_PADDLE_BYTES }>()?;
    if !matches!(extra, [0x0c, 0, seq, len, ..] if *seq != 0 && usize::from(*len) == SPLIT_PADDLE_BYTES)
        || client.endpoints.get(&0)?.pad.as_ref()?.profile.paddles != Some(Paddles::Separate)
    {
        return None;
    }
    primary_sequence(main)
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum EncryptionReply {
    Unsent,
    AwaitingAck(u64),
    Closed,
}

#[derive(Clone, Copy, PartialEq)]
enum Payload {
    Ordinary,
    Playback,
    PlaybackOnce,
}

pub(super) struct Command {
    pub(super) frame: Outbound,
    endpoint: u8,
    kind: CommandKind,
    delivery: Delivery,
}

// Discovery keeps its prebuilt frames and reserved packet numbers. During
// playback we choose the contents of a wake at dispatch, then seal once.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Outbound {
    Ready(Vec<u8>),
    Live { ap: Mac, data: Vec<u8> },
}

const PROTECTED_OVERHEAD: usize = 26 + 16; // QoS header, CCMP header and tag

#[derive(PartialEq)]
enum CommandKind {
    PauseOrStart {
        pause: bool,
    },
    Identify,
    IdentifyRetry(u8),
    GetCapabilities,
    AccessoryPower,
    FullPower,
    AudioFormat,
    Audio {
        endpoint: u8,
        stereo_start: Option<usize>,
        join: Option<crate::audio::StereoJoin>,
        expires: Instant,
    },
    Rumble {
        endpoint: u8,
        expires: Option<Instant>,
        steady: Option<[u8; 4]>,
        held: bool,
    },
    SetupAck {
        command: u8,
        sequence: u8,
        partial: bool,
    },
    SecurityRequest,
    KeepaliveAck(u8),
    Other,
}

impl Command {
    pub(super) fn protected(&self) -> bool {
        match &self.frame {
            Outbound::Ready(frame) => frame[1] & 0x40 != 0,
            Outbound::Live { .. } => true,
        }
    }

    fn wire_len(&self) -> usize {
        match &self.frame {
            Outbound::Ready(frame) => frame.len(),
            Outbound::Live { data, .. } => PROTECTED_OVERHEAD + data.len(),
        }
    }

    fn audio_endpoint(&self) -> Option<u8> {
        match self.kind {
            CommandKind::Audio { endpoint, .. } => Some(endpoint),
            _ => None,
        }
    }

    fn stereo(&self) -> bool {
        matches!(
            self.kind,
            CommandKind::Audio {
                stereo_start: Some(_),
                ..
            }
        )
    }

    // Called only when discarding this command. Carry the original
    // continuation through consecutive cuts. Mixing on every removal
    // would steepen the same fade each time the queue overflowed.
    fn take_join(&mut self) -> Option<crate::audio::StereoJoin> {
        if let CommandKind::Audio {
            stereo_start: Some(start),
            join,
            ..
        } = &mut self.kind
            && let Outbound::Live { data, .. } = &mut self.frame
        {
            return join
                .take()
                .or_else(|| Some(crate::audio::StereoJoin::new(std::mem::take(data), *start)));
        }
        None
    }

    fn carry_join(&mut self, from: crate::audio::StereoJoin) {
        if let CommandKind::Audio {
            stereo_start: Some(_),
            join,
            ..
        } = &mut self.kind
        {
            *join = Some(from);
        }
    }

    fn finish_join(&mut self) {
        if let CommandKind::Audio {
            stereo_start: Some(start),
            join,
            ..
        } = &mut self.kind
            && let Outbound::Live { data, .. } = &mut self.frame
            && let Some(from) = join.take()
        {
            from.apply(&mut data[*start..]);
        }
    }

    // A real cut can also occur on a card with no TX feedback. Soften
    // it without changing how many periods that driver may hold. Only
    // adjacent, unsealed periods of an established stream are eligible.
    fn skip_period(pending: &mut VecDeque<Self>, index: usize, stream: &StereoPacing) {
        let mut skipped = pending.remove(index).unwrap();
        if skipped.endpoint != stream.endpoint() || !skipped.stereo() {
            return;
        }
        stream.skipped();
        if let Some(next) = pending.get_mut(index)
            && next.endpoint == skipped.endpoint
            && next.stereo()
            && let Some(from) = skipped.take_join()
        {
            next.carry_join(from);
        }
    }

    fn can_follow_audio(&self, audio: &Self) -> bool {
        matches!(self.frame, Outbound::Live { .. })
            && match self.kind {
                CommandKind::Rumble { endpoint: 0, .. } => audio.stereo(),
                CommandKind::FullPower => audio.audio_endpoint().is_some(),
                _ => false,
            }
    }

    // Only one stereo stream can borrow space across missed wakes.
    // A motor update or idle timer refresh can share the first wake.
    fn stereo_run(&self, pending: &VecDeque<Self>, first: &Self, limit: usize, depth: u32) -> bool {
        let mut periods = 0;
        pending.iter().chain([self]).all(|cmd| {
            if cmd.can_follow_audio(first) {
                return first.fits_with(cmd, limit);
            }
            periods += 1;
            periods <= depth && cmd.audio_endpoint() == first.audio_endpoint() && cmd.stereo()
        })
    }

    // With unrelated commands queued, retain the newest period for
    // each endpoint so a control reply never waits behind a stream.
    fn displaced_period(
        &self,
        pending: &VecDeque<Self>,
        limit: usize,
        depth: u32,
    ) -> Option<usize> {
        if pending.len() < 2 {
            return None;
        }
        let mut oldest = [None::<usize>; 8];
        for (i, cmd) in pending.iter().chain([self]).enumerate() {
            let Some(ep) = cmd.audio_endpoint() else {
                continue;
            };
            if let Some(previous) = oldest[ep as usize].replace(i) {
                return (!self.stereo_run(pending, &pending[previous], limit, depth))
                    .then_some(previous);
            }
        }
        None
    }

    fn fits_with(&self, other: &Self, limit: usize) -> bool {
        self.wire_len() + other.wire_len() - PROTECTED_OVERHEAD <= limit
    }

    // Keep the complete period first. A standalone idle timer refresh
    // would cost a period on a pad with one wake per 8 ms. Never reach
    // past another control command, endpoint or setup exchange.
    fn combined(&self, pending: &VecDeque<Self>, limit: usize) -> Option<(usize, Vec<u8>)> {
        let next = pending.front()?;
        let (index, audio, control) = if self.can_follow_audio(next) {
            (0, next, self)
        } else if self.audio_endpoint().is_some() {
            let (index, control) = pending
                .iter()
                .enumerate()
                .find(|(_, cmd)| cmd.audio_endpoint() != self.audio_endpoint() || !cmd.stereo())?;
            if !control.can_follow_audio(self) {
                return None;
            }
            (index, self, control)
        } else {
            return None;
        };
        let (Outbound::Live { data: render, .. }, Outbound::Live { data: command, .. }) =
            (&audio.frame, &control.frame)
        else {
            return None;
        };
        audio
            .fits_with(control, limit)
            .then(|| (index, [render.as_slice(), command].concat()))
    }

    // Each of these starts a new exchange or releases a one-shot
    // response. Keep intermediate fragments and their ACKs moving.
    fn needs_response(&self, terminator: Option<(u8, u8)>) -> bool {
        match self.kind {
            CommandKind::SetupAck {
                command,
                sequence,
                partial: false,
            } => terminator == Some((command, sequence)),
            CommandKind::SecurityRequest | CommandKind::GetCapabilities => true,
            CommandKind::Identify | CommandKind::IdentifyRetry(_) => self.protected(),
            _ => false,
        }
    }

    fn diagnostic_kind(&self) -> SetupCommand {
        match self.kind {
            CommandKind::PauseOrStart { pause: true } => SetupCommand::Pause,
            CommandKind::PauseOrStart { pause: false } => SetupCommand::Start,
            CommandKind::Identify => SetupCommand::Identify,
            CommandKind::IdentifyRetry(_) => SetupCommand::IdentifyRetry,
            CommandKind::GetCapabilities => SetupCommand::GetCapabilities,
            CommandKind::SetupAck {
                command: crate::gip::EXTENDED,
                ..
            } => SetupCommand::CapabilitiesAck,
            CommandKind::SetupAck { command: 4, .. } => SetupCommand::MetadataAck,
            _ => SetupCommand::Other,
        }
    }

    // A queued Identify retry marks an unfinished discovery round. Never
    // discard a standalone Start or other output after discovery.
    fn retire_discovery(pending: &mut VecDeque<Self>) {
        if pending
            .iter()
            .any(|c| matches!(c.kind, CommandKind::IdentifyRetry(_)))
        {
            pending.retain(|c| {
                !matches!(
                    c.kind,
                    CommandKind::PauseOrStart { .. }
                        | CommandKind::Identify
                        | CommandKind::IdentifyRetry(_)
                )
            });
        }
    }

    pub(super) fn security_fragment(&self) -> Option<&[u8]> {
        let Outbound::Ready(frame) = &self.frame else {
            return None;
        };
        let data = frame.get(26..)?;
        // Include the zero-length terminator of a fragmented host key.
        // Security Complete is a separate, non-reliable command (0x20).
        (!self.protected() && matches!(data, [6, 0x30 | 0xf0 | 0xb0 | 0xa0, _, _, ..]))
            .then_some(data)
    }
}

// A controller in power-save mode opens one receive window per uplink.
// Keep only outbound commands here. Inbound input never waits for a poll.
pub(super) const MAX_PENDING: usize = 16;
// Use the voice access category for short controller commands. On the
// MT7922 the controller answered Identify at TID 6 after TID 0 timed out.
// Set the traffic ID before sealing, as it is part of the CCMP nonce and AAD.
pub(super) const COMMAND_TID: u8 = 6;
// Empty replies compete with other pads' uplinks. Their pacing is
// independent of setup TX rates, command delivery and hardware ACKs.
pub(super) const EMPTY_INTERVAL: Duration = Duration::from_millis(62);

// A normal Hello in the 43f0 trace arrived after about 0.51 s. Require
// sustained traffic as well as elapsed time, so neither a burst nor a
// quiet link triggers recovery. Replay uses the same threshold.
pub(super) fn poll_stall(age: Duration, polls: u32) -> bool {
    age >= Duration::from_secs(2) && polls >= 128
}

impl Peer {
    pub(super) fn new(ap: Mac, peer: Mac, delivery: ControllerDelivery) -> Self {
        let mut null = wire::frame(0x02c8, ap, peer, &[0, 0]);
        null[2] = 100;
        Self {
            mac: peer,
            last_seen: Instant::now(),
            burst_start: None,
            terminator: None,
            sequence: Cell::new(0),
            polls: 0,
            repeats: 0,
            before_hello: None,
            last_poll: None,
            last_setup_seq: [None; 16],
            start_sent: false,
            pause_retried: false,
            encryption_reply: Cell::new(EncryptionReply::Unsent),
            defer_first_poll: Cell::new(false),
            protected_setup: OnceCell::new(),
            setup: true,
            rejoin: None,
            more_data: false,
            series_default: false,
            setup_recovery: false,
            route: Default::default(),
            learning: false,
            recovery: Recovery::default(),
            timing_context: None,
            noack_refused: Cell::new(false),
            wake_reply: None,
            next_empty: None,
            last_empty: None,
            shared_rumble: None,
            play: Play::default(),
            meter: None,
            delivery,
            tx: None,
            identify_sent: None,
            identify_probe: None,
            reported: false,
            rated: None,
            // U-APSD already sends a QoS null when its queue is empty.
            skip_empty: delivery == ControllerDelivery::DriverUapsd,
            awaiting_trigger: false,
            null: null.try_into().unwrap(),
            pending: RefCell::new(VecDeque::with_capacity(MAX_PENDING)),
            audio: Cell::default(),
            audio_frame_limit: usize::MAX,
            render_once_refused: Cell::new(false),
            setup_contention: false,
            last_render: None,
            stereo: StereoPacing::default(),
            replaced_render: Cell::default(),
            render_pause: None,
            failed_accessories: Cell::default(),
            tx_failure: Cell::new(None),
            key: None,
        }
    }

    pub(super) fn no_setup_data(&self) -> bool {
        self.key.is_none() && self.last_setup_seq.iter().all(Option::is_none)
    }

    pub(super) fn sustained_polls(&self) -> bool {
        self.before_hello.is_some_and(|(start, count)| {
            poll_stall(self.last_seen.saturating_duration_since(start), count)
        }) && !self.shutdown_pending()
    }

    // Summarize evidence already collected during setup. A successful
    // submission alone cannot establish that the controller heard us.
    pub(super) fn setup_stage(&self) -> &'static str {
        if self.key.is_some() {
            "installed link key"
        } else if self.start_sent {
            "submitted START"
        } else if self.identify_sent.is_some() {
            "submitted Identify after Hello"
        } else if !self.no_setup_data() {
            "received setup data"
        } else if self.polls != 0 {
            "received QoS polls but no controller Hello"
        } else {
            "submitted association reply but received no QoS polls or controller Hello"
        }
    }

    pub(super) fn finish_setup(&mut self, connected: bool) {
        // Keep measurements and the retry hint for the first report of
        // this link, but never carry a discovery timer into gameplay.
        self.setup_recovery = false;
        self.wake_reply = None;
        if let Some(mut counters) = self.protected_setup.take() {
            counters.polls = self.polls.saturating_sub(counters.polls_before);
            counters.queued = self.pending.borrow().len();
            super::mark(super::Evidence::ProtectedSetup {
                connected,
                counters: *counters,
            });
        }
    }

    pub(super) fn encode(&self, ap: Mac, secure: bool, data: &[u8]) -> io::Result<Vec<u8>> {
        // Reserve the whole command once, including the CCMP header and tag.
        let mut frame = Vec::with_capacity(26 + data.len() + if secure { 16 } else { 0 });
        frame.extend(wire::header(
            if secure { 0x4288 } else { 0x0288 },
            ap,
            self.mac,
        ));
        frame[2] = 160;
        frame.extend([COMMAND_TID, 0]);
        if secure {
            let key = self
                .key
                .as_ref()
                .ok_or_else(|| io::Error::other("missing Wi-Fi link key"))?;
            let header = *frame.first_chunk().unwrap();
            key.seal(&header, data, &mut frame)?;
        } else {
            frame.extend(data);
        }
        Ok(frame)
    }

    // A single wake can carry several GIP messages. Let reassembly produce
    // the cumulative ACK before choosing a response, including for fragments
    // that implicitly need an ACK at the start or end of a transfer.
    pub(super) fn setup_window(&mut self, mut data: &[u8]) -> bool {
        let pending = self.pending.get_mut();
        let mut defer = false;
        while let Some((frame, rest)) = crate::gip::Frame::decode(data) {
            data = rest;
            if !frame.valid_flags() || frame.endpoint() != 0 || frame.flags & SYSTEM == 0 {
                continue;
            }
            // Queue Identify while processing Hello so the first U-APSD
            // trigger after it can release the command.
            if self.delivery == ControllerDelivery::DriverUapsd
                && frame.command == 2
                && self.key.is_none()
                && pending.is_empty()
            {
                defer = true;
            }
            if frame.command == 4 && frame.starts_message() && !frame.payload.is_empty() {
                Command::retire_discovery(pending);
                self.identify_probe = None;
            }
            let capabilities = self.key.is_some() && frame.capabilities().is_some();
            if capabilities {
                pending.retain(|c| c.kind != CommandKind::GetCapabilities);
            }
            if (frame.command == 4 || capabilities || (frame.command == 6 && self.key.is_none()))
                && frame.may_need_ack()
                && pending
                    .front()
                    .is_none_or(|c| matches!(c.kind, CommandKind::SetupAck { .. }))
            {
                defer = true;
            }
            // Either the transport ACK or the actual security response can
            // supersede a queued retry before it takes this wake window.
            if self.key.is_none() {
                let transport_ack = frame.command == 1
                    && frame.flags == SYSTEM
                    && matches!(frame.payload, [0, 6, ..] if frame.payload.len() == 9);
                if transport_ack && pending.is_empty()
                    || (transport_ack || frame.command == 6)
                        && pending.iter().any(|c| c.security_fragment().is_some())
                {
                    defer = true;
                }
            }
        }
        defer
    }

    // A delayed completion for another request must not cancel the next
    // command. Only plain Identify has a recognizable TX status here.
    pub(super) fn acknowledge_identify(&mut self, sequence: u16, request: u8) {
        // Both copies can reach the controller before either status
        // arrives. If the original worked, keep its rate.
        if self.identify_probe == Some((sequence.wrapping_add(0x10), request)) {
            self.identify_probe = None;
            return;
        }
        if self.sequence.get() == sequence.wrapping_add(0x10) {
            if self.identify_probe == Some((sequence, request)) && self.key.is_none() {
                self.tx = Some(Tx::DriverRate);
                self.identify_probe = None;
                return;
            }
            self.pending.get_mut().pop_front_if(|cmd| {
                cmd.kind == CommandKind::IdentifyRetry(request) && !cmd.protected()
            });
        }
    }

    pub(super) fn driver_rate(&self, io: &impl Air) -> bool {
        self.choose_rate(self.tx, io)
    }

    fn choose_rate(&self, tx: Option<Tx>, io: &impl Air) -> bool {
        if !self.setup
            && let Some(rate) = self.play.driver_rate
        {
            return rate;
        }
        tx.map_or(io.policy().driver_rate, |tx| tx != Tx::Fixed)
    }

    // Empty replies and data use a single sequence space on the Xbox
    // adapter. Assign at delivery, after the queue order is known. CCMP
    // masks these twelve sequence bits out of the authenticated header.
    pub(super) fn transmit(&self, io: &impl Air, frame: &mut [u8]) -> io::Result<()> {
        self.transmit_at(io, frame, self.driver_rate(io), Payload::Ordinary)
    }

    fn transmit_at(
        &self,
        io: &impl Air,
        frame: &mut [u8],
        driver_rate: bool,
        payload: Payload,
    ) -> io::Result<()> {
        let seq = self.sequence.get();
        frame[22..24].copy_from_slice(&seq.to_le_bytes());
        if self.single_attempt()
            && frame[0] == 0xc8
            && let Ok(null) = (&*frame).try_into()
        {
            if let Err(e) =
                io.transmit_null_once(null, self.setup, driver_rate || self.route.enabled)
            {
                // A driver may support the normal rate but reject TX_NOACK.
                // Retry only a definitive rejection, never an ambiguous write.
                if !super::unsupported(&e) {
                    return Err(e);
                }
                self.noack_refused.set(true);
                io.transmit(frame, self.setup, driver_rate)?;
            }
        } else if payload != Payload::Ordinary && !self.setup {
            let once = payload == Payload::PlaybackOnce && !self.render_once_refused.get();
            if let Err(e) = io.transmit_playback(frame, driver_rate, once) {
                if !once || !super::unsupported(&e) {
                    return Err(e);
                }
                self.render_once_refused.set(true);
                io.transmit_playback(frame, driver_rate, false)?;
            }
        } else {
            io.transmit(frame, self.setup, driver_rate)?;
        }
        self.sequence.set(seq.wrapping_add(0x10));
        Ok(())
    }

    pub(super) fn shutdown_pending(&self) -> bool {
        self.awaiting_trigger || !self.pending.borrow().is_empty()
    }

    pub(super) fn every_wake(&self) -> bool {
        self.route.enabled || self.series_default || self.recovery.every_wake()
    }

    fn single_attempt(&self) -> bool {
        !self.noack_refused.get() && self.precise_wake()
    }

    pub(super) fn slow_wake(&self, now: Instant) -> bool {
        !self.setup
            && self.recovery.slow_wake(
                now.saturating_duration_since(self.last_seen),
                self.series_default || self.route.enabled,
            )
    }

    fn wake_delay(&self, gap: Duration) -> Option<Duration> {
        if self.setup || self.route.enabled {
            return None;
        }
        self.recovery.slow_delay(gap, self.series_default)
    }

    pub(super) fn precise_wake(&self) -> bool {
        (self.setup && self.setup_recovery)
            || self.every_wake()
            || self.recovery.delay().is_some()
            || (self.learning && self.recovery.anticipate_idle())
    }

    pub(super) fn reassociation(&mut self, now: Instant) {
        if self.route.installed
            && self.route.enabled
            && self
                .recovery
                .cycle()
                .is_some_and(|p| now.saturating_duration_since(self.last_seen) >= p * 6)
        {
            self.route.rejoined_after_gap();
        }
        if self.learning {
            self.recovery.reassociation(now, self.last_seen);
        }
    }

    pub(super) fn stop_recovery(&mut self, id: u8, now: Instant) {
        self.route.retry_late = false;
        if self.route.enabled {
            self.select_route(id, now, false);
            self.recovery = Recovery::default();
        }
        if self.setup_recovery {
            self.setup_recovery = false;
            self.wake_reply = None;
            self.recovery = Recovery::default();
        }
        if self.learning {
            let active = self.recovery.every_wake()
                || self.recovery.delay().is_some()
                || self.recovery.anticipate_idle();
            self.learning = false;
            self.timing_context = None;
            self.recovery = Recovery::default();
            if active {
                self.wake_reply = None;
                if !self.series_default {
                    self.next_empty.get_or_insert(now);
                }
                self.recovery.announce(id);
            }
        }
    }

    pub(super) fn restore_timings(&mut self, id: u8, replies: crate::status::Timings) {
        self.wake_reply = None;
        self.recovery.restore(replies);
        if self.every_wake() {
            self.next_empty = None;
        }
        session_info!("Slot {id} · Adaptive timing · restored profile");
        self.recovery.announce(id);
    }

    pub(super) fn select_route(&mut self, id: u8, now: Instant, enable: bool) {
        self.route.select(enable);
        self.wake_reply = None;
        self.learning = false;
        self.timing_context = None;
        if enable {
            self.next_empty = None;
            session_info!("Slot {id} · Adaptive timing · trying direct empty replies");
        } else {
            if !self.setup {
                // Discard predictions from before the station trial. Saved
                // host offsets will be rechecked against a fresh clock.
                self.recovery = Recovery::default();
                if !self.every_wake() {
                    self.next_empty = Some(now);
                }
            }
            session_info!("Slot {id} · Adaptive timing · host timing restored");
        }
    }

    pub(super) fn update_recovery(&mut self, id: u8, now: Instant, eligible: bool) {
        if self.route.enabled {
            return;
        }
        if !eligible || self.skip_empty || self.delivery != ControllerDelivery::HostManaged {
            self.stop_recovery(id, now);
            return;
        }
        self.learning = true;
        let old = self.recovery.state();
        self.recovery.expire(now);
        if old != self.recovery.state() {
            self.wake_reply = None;
            self.recovery.announce(id);
        }
    }

    pub(super) fn observe_input(&mut self, id: u8, now: Instant, previous: Instant, seq: u8) {
        if self.skip_empty
            || self.tx_failure.get().is_some()
            || now.elapsed() >= Duration::from_millis(10)
        {
            self.interrupt_recovery(now);
            return;
        }
        if self.route.enabled {
            self.route
                .report(id, now, previous, self.more_data, self.recovery.cycle());
            return;
        }
        let old = self.recovery.state();
        self.recovery.report(now, seq, self.more_data, previous);
        if old != self.recovery.state() {
            if self.every_wake() {
                self.next_empty = None;
            } else {
                self.next_empty.get_or_insert(now);
            }
            // A new timing estimate applies to this real wake. A report
            // interleaved with a more recent poll must not arm a timer.
            let gap = now.saturating_duration_since(previous);
            let delay = self.wake_delay(gap);
            if delay.is_some() || !self.precise_wake() {
                let early = self.wake_reply.take().and_then(|r| r.early);
                self.wake_reply = delay.map(|delay| WakeReply {
                    due: now + delay,
                    early,
                });
                let (_, _, _, predicting) = old;
                if !predicting && let Some((due, _)) = early {
                    session_info!(
                        "Slot {id} · Adaptive timing · first active reply scheduled in {} µs after rest · wake gap {} µs",
                        due.saturating_duration_since(now).as_micros(),
                        gap.as_micros()
                    );
                }
            }
            self.recovery.announce(id);
        }
    }

    fn interrupt_recovery(&mut self, now: Instant) {
        if self.learning {
            self.recovery.interrupt();
            self.wake_reply = None;
            if !self.every_wake() {
                self.next_empty.get_or_insert(now);
            }
        }
    }

    // A timer is never a receive event. It cannot renew last_seen, grant
    // a command window or cause another timer to be armed.
    pub(super) fn wake_timeout(
        &mut self,
        io: &impl Air,
        now: Instant,
        timeout: Duration,
    ) -> io::Result<Duration> {
        let Some(reply) = &mut self.wake_reply else {
            return Ok(timeout);
        };
        // On short report cycles the next fast wake can arrive before
        // the normal three millisecond timer tolerance has expired.
        let early = reply.early.filter(|&(_, end)| now < end);
        let due = early.map_or(reply.due, |(at, _)| at);
        if now < due {
            if self.precise_wake() {
                return Ok(timeout.min(due - now));
            }
            // poll(2) truncates fractional milliseconds.
            return Ok(timeout.min((due - now).max(Duration::from_millis(1))));
        }
        let timeout = if early.is_some() {
            reply.early = None;
            timeout.min(reply.due - now)
        } else {
            self.wake_reply = None;
            timeout
        };
        if now - due < Duration::from_millis(3)
            && !self.skip_empty
            && self.tx_failure.get().is_none()
            && self.pending.get_mut().is_empty()
        {
            let mut null = self.null;
            match self.transmit(io, &mut null) {
                // The shifted ordinary reply must never count as a
                // submission of the slow prediction.
                Ok(()) if early.is_some() => (),
                Ok(()) => self
                    .recovery
                    .submitted(now, due.saturating_duration_since(self.last_seen)),
                Err(e) if tx_rejected(&e) => self.interrupt_recovery(now),
                Err(e) if super::unsupported(&e) => self.skip_empty = true,
                result => result?,
            }
        }
        Ok(timeout)
    }

    pub(super) fn crowded_render(&self, now: Instant) -> bool {
        self.last_render
            .is_some_and(|sent| now.saturating_duration_since(sent) < crate::audio::INTERVAL / 2)
            && self
                .replaced_render
                .get()
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(65))
    }

    // One recorded Series Hello through the metadata terminator took
    // 48.6 ms, and 56.4 ms on rejoin without playback. Keep the next
    // eight periods clear for that exchange. Even repeated Hello packets
    // cannot extend the window or reopen it on every wake.
    pub(super) fn make_room(&mut self, now: Instant, discovery: bool) {
        if self.setup
            || self.delivery != ControllerDelivery::HostManaged
            || self
                .render_pause
                .is_some_and(|(_, cooldown)| now < cooldown)
        {
            return;
        }
        let (window, cooldown) = if discovery {
            (
                crate::audio::INTERVAL * 8,
                crate::gip::RequestTimer::INTERVAL,
            )
        } else if self
            .replaced_render
            .get()
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(65))
        {
            (crate::audio::INTERVAL, Duration::from_millis(250))
        } else {
            return;
        };
        self.render_pause = Some((now + window, now + cooldown));
    }

    pub(super) fn respond(
        &mut self,
        io: &impl Air,
        now: Instant,
        multiple: bool,
        split: bool,
    ) -> io::Result<()> {
        self.respond_to(io, now, multiple, split, &[])
    }

    pub(super) fn playback_status(&mut self, sequence: u16, len: usize, acked: bool, now: Instant) {
        let waiting = self
            .pending
            .get_mut()
            .iter()
            .filter(|cmd| cmd.endpoint == self.stereo.endpoint() && cmd.stereo())
            .count();
        if self.stereo.status(sequence, len, acked, now, waiting) {
            if acked {
                self.audio.get_mut().stereo_acked += 1;
            } else {
                self.audio.get_mut().stereo_unacked += 1;
            }
        }
    }

    pub(super) fn stereo_endpoint(&self) -> Option<u8> {
        (self.stereo.endpoint() != 0).then_some(self.stereo.endpoint())
    }

    pub(super) fn reset_stereo(&mut self) {
        self.stereo = StereoPacing::default();
    }

    pub(super) fn share_with_gamepad(&mut self, active: bool) {
        self.stereo.competing_input = active;
    }

    pub(super) fn stereo_busy(&self, now: Instant) -> bool {
        self.host_playback(false) && self.stereo.busy(now)
    }

    pub(super) fn assisting_stereo(&self, now: Instant) -> bool {
        self.host_playback(false) && self.stereo.active(now)
    }

    pub(super) fn playback_rate(
        &mut self,
        now: Instant,
        current: PlaybackRate,
        allow_lower: bool,
        signal: Option<i8>,
        queue: PlaybackQueue,
    ) -> PlaybackRate {
        if self.host_playback(false) {
            self.stereo.rate(now, current, allow_lower, signal, queue)
        } else {
            PlaybackRate::Normal
        }
    }

    fn host_playback(&self, split: bool) -> bool {
        !split && !self.setup && self.delivery == ControllerDelivery::HostManaged
    }

    // Only a successful stereo transmission can grant an extra send.
    // An existing real wake may also be finishing its short deferral.
    // Leave controls, rumble pairs, mixed streams and stale periods for
    // the next real wake, which owns expiry and command ordering. A
    // returned time only requests another eligibility check.
    pub(super) fn service_stereo(
        &mut self,
        io: &impl Air,
        now: Instant,
        multiple: bool,
    ) -> io::Result<Option<Instant>> {
        use crate::audio::INTERVAL;
        if !io.policy().observe_stereo()
            || self.setup
            || self.route.blocked
            || self.tx_failure.get().is_some()
            || self.delivery != ControllerDelivery::HostManaged
            || now.saturating_duration_since(self.last_seen) >= INTERVAL * 9
        {
            return Ok(None);
        }
        let confirmed = self.stereo.follow(now);
        if !confirmed && self.stereo.comparison.is_none() {
            return Ok(None);
        }
        let Some(last) = self.last_render else {
            return Ok(None);
        };
        let pending = self.pending.get_mut();
        let Some(first) = pending.front() else {
            return Ok(None);
        };
        if first.endpoint != self.stereo.endpoint()
            || first.wire_len() > self.audio_frame_limit
            || !pending
                .iter()
                .all(|cmd| cmd.endpoint == first.endpoint && cmd.stereo())
        {
            return Ok(None);
        }
        let CommandKind::Audio { expires, .. } = first.kind else {
            return Ok(None);
        };
        let release = self
            .stereo
            .comparison
            .as_mut()
            .and_then(|trial| trial.release(now, self.last_seen, expires, confirmed));
        let due = if let Some(due) = release {
            due
        } else if !confirmed {
            return Ok(None);
        } else if !self.stereo.active(now) {
            // After a clean run, cover one missing wake before enabling
            // sustained recovery. Only the last actual wake can supply
            // this credit. Its replacement cannot start another timer.
            if self.setup_contention || last != self.last_seen || now >= last + INTERVAL * 2 {
                return Ok(None);
            }
            last + INTERVAL * 3 / 2
        } else if self.setup_contention {
            last + JOIN_GUARD
        } else if pending.len() == 1 {
            last + self.stereo.single_gap()
        } else {
            last + Duration::from_millis(1)
        };
        if expires <= now.max(due) {
            return Ok(None);
        }
        if now < due {
            return Ok(Some(due));
        }
        // A rejected write stays queued for the next real wake.
        let command = pending.pop_front();
        self.send_reply(io, now, multiple, false, false, command)?;
        if self.last_render != Some(now) {
            self.stereo.refused();
            if let Some(trial) = &mut self.stereo.comparison {
                trial.cancel_hold(now);
            }
        } else {
            self.audio.get_mut().stereo_assisted += 1;
        }
        Ok(None)
    }

    pub(super) fn respond_to(
        &mut self,
        io: &impl Air,
        now: Instant,
        multiple: bool,
        split: bool,
        data: &[u8],
    ) -> io::Result<()> {
        if self.tx_failure.get().is_some() {
            return Ok(());
        }
        if split && self.setup {
            // On a time-shared GO we saw bursts of 8 ms wakes separated
            // by 56 ms gaps. Anchor to actual traffic, not a beacon clock.
            if now.saturating_duration_since(self.last_seen) >= Duration::from_millis(32) {
                self.burst_start = Some(now);
            }
        } else {
            self.burst_start = None;
        }
        let gap = now.saturating_duration_since(self.last_seen);
        let measure = io.policy().wake_recovery
            && !self.skip_empty
            && (self.setup
                || self.learning
                || self.series_default
                || self.route.enabled
                || self.route.input_accessory()
                || (multiple && !split));
        let sample = measure
            .then(|| self.route.primary_gap(now, gap, data))
            .flatten();
        if let Some(interval) = sample {
            self.recovery.wake(interval);
        }
        // A new wake supersedes any prediction for the previous one.
        self.wake_reply = if !self.skip_empty {
            self.wake_delay(gap).map(|delay| WakeReply::at(now + delay))
        } else {
            None
        };
        let previous = self.last_seen;
        self.last_seen = now;
        if let Some(meter) = &mut self.meter {
            meter.wake(now);
        }
        self.awaiting_trigger = false;
        let host_playback = self.host_playback(split && !io.policy().split_stereo);
        let paced = host_playback && (io.fast_playback() || self.stereo.active(now));
        if paced {
            self.stereo.wake(gap);
        }
        let pending = self.pending.get_mut();
        // Check both components before combining them. A stop has no expiry.
        let mut expired_join = None;
        pending.retain_mut(|command| {
            // Only the immediately adjacent fresh period may take the
            // splice. A control or another endpoint breaks continuity.
            let prior = expired_join.take();
            !matches!(command.delivery, Delivery::Query { expires, .. } if now >= expires)
                && match command.kind {
                    CommandKind::Rumble { .. } => command.refresh_rumble(now),
                    CommandKind::Audio { expires, .. } if now >= expires => {
                        self.audio.get_mut().expired += 1;
                        if command.endpoint == self.stereo.endpoint()
                            && now - expires < crate::audio::INTERVAL
                        {
                            expired_join = command.take_join();
                        }
                        false
                    }
                    CommandKind::Audio { .. } if command.wire_len() > self.audio_frame_limit => {
                        self.audio.get_mut().oversized += 1;
                        false
                    }
                    CommandKind::Audio { .. } if command.endpoint == self.stereo.endpoint() => {
                        if let Some(from) = prior {
                            command.carry_join(from);
                        }
                        true
                    }
                    _ => true,
                }
        });
        // A microphone wake can arrive just after the next render tick.
        // Allow two consecutive fresh periods when there is still time to
        // catch up. With confirmed feedback the stereo queue can
        // drain on completions too, up to each period's deadline.
        let shared_playback = multiple && host_playback && io.policy().wake_recovery;
        if shared_playback && pending.iter().any(|c| c.audio_endpoint().is_some()) {
            let mut seen = 0u8;
            let jitter = pending.len() == 2
                && pending[0].audio_endpoint() == pending[1].audio_endpoint()
                && gap < 2 * crate::audio::INTERVAL
                && !self.setup_contention
                && matches!(pending[0].kind,CommandKind::Audio{expires,..} if expires>now+crate::audio::INTERVAL);
            for i in (0..pending.len()).rev() {
                if let Some(index) = pending[i].audio_endpoint() {
                    if paced
                        && pending[i].stereo()
                        && (io.fast_playback() || index == self.stereo.endpoint())
                    {
                        continue;
                    }
                    if !jitter && seen & (1 << index) != 0 {
                        Command::skip_period(pending, i, &self.stereo);
                        self.audio.get_mut().superseded += 1;
                        self.replaced_render.set(Some(now));
                    }
                    seen |= 1 << index;
                }
            }
            // Only unsealed commands can pass a waiting render. Preserve
            // control order and commands that can share a period.
            if let Some(i) = pending.iter().position(|c| c.audio_endpoint().is_none()) {
                if i != 0 && matches!(pending[i].frame, Outbound::Live { .. }) {
                    let cmd = pending.remove(i).unwrap();
                    pending.push_front(cmd);
                }
            } else if self.render_pause.is_some_and(|(until, _)| now <= until)
                || self.last_render.is_some_and(|last| {
                    now.saturating_duration_since(last) < Duration::from_millis(1)
                })
            {
                // A later real wake can still carry the newest period.
                return Ok(());
            }
        }
        if paced
            && !pending.is_empty()
            && pending
                .iter()
                .all(|cmd| cmd.endpoint == self.stereo.endpoint() && cmd.stereo())
            && (self
                .stereo
                .full(now, self.setup_contention, !multiple && !split)
                || (multiple
                    && (!split || io.policy().split_stereo)
                    && !self.setup_contention
                    && !self.more_data
                    && !self.route.blocked
                    && pending.len() == 1
                    && matches!(pending[0].kind, CommandKind::Audio { expires, .. }
                        if expires > now + crate::audio::INTERVAL
                            && self.stereo.yield_to_input(now, expires)))
                || !multiple
                    && io.adjustable_rate() == Some(PlaybackRate::Lower)
                    && self.stereo.assisted_in_flight(now, previous))
        {
            return Ok(());
        }
        // Leave room to hear a reply by using the first two wakes after
        // a gap. If the gaps stop, release within one normal ACK interval.
        // Never reorder the queue or extend a protocol deadline.
        if self.burst_start.is_some_and(|start| {
            let age = now.saturating_duration_since(start);
            age > Duration::from_millis(12) && age < Duration::from_millis(100)
        }) && pending
            .front()
            .is_some_and(|cmd| cmd.needs_response(self.terminator))
        {
            return Ok(());
        }
        // The input has already arrived. Only an extension of an already
        // running effect can wait here, never another queued command.
        if multiple
            && !self.setup
            && !self.setup_contention
            && !self.route.blocked
            && !self.more_data
            && pending.len() == 1
            && let Some(rumble) = &self.shared_rumble
            && rumble.hold_renewal(&mut pending[0], now)
        {
            return Ok(());
        }
        // Leave commands unencoded until DEL_STATION is acknowledged.
        // An encrypted retransmission here could remain buffered by the AP.
        let command = if self.route.blocked {
            // While the worker releases the station, continue to answer
            // live play and idle wakes. Silence here can keep the Series
            // on slow polling even after the first stick report.
            if !pending.is_empty() && (!self.route.enabled || self.setup) {
                return Ok(());
            }
            None
        } else {
            pending.pop_front()
        };
        // The Series re-associates during continuous input when the MT7922
        // leaves seven out of eight wakes unanswered. An old null must
        // never compete with the next wake's command.
        if command.is_none() && (self.skip_empty || self.next_empty.is_some_and(|due| now < due)) {
            return Ok(());
        }
        // Joining pads can poll every 8 ms. Space only optional replies
        // on the slow path. A direct station can answer promptly while
        // the controller completes its handshake.
        if command.is_none()
            && multiple
            && !split
            && self.setup
            && (self.key.is_none() || !self.route.installed)
            && io.fast_playback()
            && data.is_empty()
            && !self.more_data
            && self
                .last_empty
                .is_some_and(|at| now.saturating_duration_since(at) < crate::audio::INTERVAL * 3)
        {
            return Ok(());
        }
        if command.is_none()
            && paced
            && pending.is_empty()
            && !self.more_data
            && self
                .last_render
                .is_some_and(|at| now.saturating_duration_since(at) < crate::audio::INTERVAL * 3)
        {
            return Ok(());
        }
        if command.is_none()
            && multiple
            && !split
            && !self.setup
            && pending.is_empty()
            && !self.more_data
            && (data.is_empty() || primary_sequence(data).is_some())
            && (self.route.yield_fast_reply(now, gap)
                || (!data.is_empty() && self.yield_after_motor(now))
                || self
                    .route
                    .yield_during_playback(now, gap, data.is_empty(), self.last_empty))
        {
            return Ok(());
        }
        if command.is_none() && !multiple && !split && !self.route.enabled {
            if self.learning
                && primary_sequence(data).is_some()
                && let Some(reply) =
                    WakeReply::for_return(&self.recovery, self.wake_reply.as_ref(), now, gap)
            {
                self.wake_reply = Some(reply);
                return Ok(());
            }
            let delay = if self.learning {
                self.recovery.active_delay(now, previous)
            } else if self.setup
                && self.setup_recovery
                && self.key.is_some()
                && self.encryption_reply.get() == EncryptionReply::Unsent
                && self.polls.is_multiple_of(4)
            {
                // After a confirmation stall, move one in four optional
                // nulls towards the following poll. Never defer a command.
                self.recovery.next_poll(gap)
            } else {
                None
            };
            if let Some(delay) = delay {
                self.wake_reply = Some(WakeReply::at(now + delay));
                return Ok(());
            }
        }
        self.send_reply(io, now, multiple, split, sample.is_some(), command)
    }

    fn send_reply(
        &mut self,
        io: &impl Air,
        now: Instant,
        multiple: bool,
        split: bool,
        measure: bool,
        mut command: Option<Command>,
    ) -> io::Result<()> {
        // Reuse the second wake window already reserved for Identify.
        // An ACK or response cancels it before a rate change is needed.
        let identify = self.tx.is_some()
            && self.key.is_none()
            && command.as_ref().is_some_and(|cmd| {
                !cmd.protected()
                    && matches!(
                        cmd.kind,
                        CommandKind::Identify | CommandKind::IdentifyRetry(_)
                    )
            });
        let mut rate = self.tx;
        let probe = match command.as_ref().map(|c| &c.kind) {
            Some(CommandKind::IdentifyRetry(request)) if identify && rate == Some(Tx::Fixed) => {
                Some((self.sequence.get(), *request))
            }
            _ => None,
        };
        if probe.is_some() {
            rate = Some(Tx::DriverRate);
        }
        let mut null = self.null;
        let diagnostic = self.protected_setup.get().and_then(|_| {
            let cmd = command.as_ref().filter(|c| c.protected())?;
            Some(cmd.diagnostic_kind())
        });
        // A control at the front can share the next stereo period.
        // Apply the fade once, before combining or sealing either form.
        if let Some(cmd) = &mut command {
            cmd.finish_join();
            if let Some(next) = self.pending.get_mut().front_mut()
                && cmd.can_follow_audio(next)
                && next.fits_with(cmd, self.audio_frame_limit)
            {
                next.finish_join();
            }
        }
        let combined = command
            .as_ref()
            .and_then(|cmd| cmd.combined(self.pending.get_mut(), self.audio_frame_limit));
        let keepalive_ack = command
            .as_ref()
            .is_some_and(|c| matches!(c.kind, CommandKind::KeepaliveAck(_)));
        let stream = combined.is_some()
            || command.as_ref().is_some_and(|c| {
                matches!(
                    c.kind,
                    CommandKind::Rumble { .. } | CommandKind::Audio { .. }
                )
            });
        // Only standalone time-limited PCM can forgo radio retries.
        // A control command always needs retries, even when paired.
        let host_playback = self.host_playback(split && !io.policy().split_stereo);
        let payload = if combined.is_some() {
            Payload::Playback
        } else if command
            .as_ref()
            .is_some_and(|c| c.audio_endpoint().is_some())
        {
            if multiple
                && host_playback
                && io.policy().wake_recovery
                && self.setup_contention
                && !io.fast_playback()
                && io.policy().fixed_stereo.contains(&true)
            {
                Payload::PlaybackOnce
            } else {
                Payload::Playback
            }
        } else {
            Payload::Ordinary
        };
        // When a waiting control moved to the front, the stereo
        // period comes from the queue instead of the current command.
        let track = if payload == Payload::Playback && host_playback && io.policy().observe_stereo()
        {
            command
                .as_ref()
                .filter(|c| c.stereo())
                .or_else(|| {
                    combined
                        .as_ref()
                        .and_then(|(i, _)| self.pending.get_mut().get(*i))
                        .filter(|c| c.stereo())
                })
                .map(|c| c.endpoint)
        } else {
            None
        };
        let mut encoded;
        let frame = match command.as_mut().map(|c| &mut c.frame) {
            Some(Outbound::Ready(frame)) => frame.as_mut_slice(),
            Some(Outbound::Live { ap, data }) => {
                let body = combined
                    .as_ref()
                    .map_or(data.as_slice(), |(_, bytes)| bytes);
                encoded = self.encode(*ap, true, body)?;
                encoded.as_mut_slice()
            }
            None => &mut null,
        };
        let mut result = self.transmit_at(io, frame, self.choose_rate(rate, io), payload);
        if frame[0] == 0xc8
            && let Some(meter) = &mut self.meter
        {
            meter.empty(u16::from_le_bytes([frame[22], frame[23]]), result.is_ok());
        }
        // Only a definite rate refusal is safe to retry in this window.
        // A busy socket leaves both the queue and last working rate intact.
        if matches!(rate, Some(Tx::Fixed | Tx::DriverRate))
            && self.key.is_none()
            && result.as_ref().is_err_and(super::unsupported)
        {
            let driver = rate == Some(Tx::Fixed);
            rate = Some(if driver { Tx::DriverRate } else { Tx::Fixed });
            result = self.transmit_at(io, frame, driver, Payload::Ordinary);
        }
        if measure && frame[0] == 0xc8 && result.is_ok() && !self.single_attempt() {
            self.recovery
                .sent(u16::from_le_bytes([frame[22], frame[23]]), now);
        }
        if let Some(command) = diagnostic
            && let Some(trace) = self.protected_setup.get_mut()
        {
            // Correlate the first setup commands with the 802.11 sequence
            // numbers in the scrubbed trace. Bound repeated backpressure.
            if trace.submitted + trace.rejected < 32 {
                super::mark(super::Evidence::SetupTx {
                    command,
                    sequence: u16::from_le_bytes([frame[22], frame[23]]) >> 4,
                    submitted: result.is_ok(),
                    errno: result.as_ref().err().and_then(io::Error::raw_os_error),
                });
            }
            if result.is_ok() {
                trace.submitted += 1;
                match command {
                    SetupCommand::Identify | SetupCommand::IdentifyRetry => trace.identify += 1,
                    SetupCommand::MetadataAck => trace.metadata_acks += 1,
                    _ => (),
                }
            } else {
                trace.rejected += 1;
            }
        }
        match result {
            Ok(()) => {
                if let Some(endpoint) = track {
                    self.stereo.submitted(
                        endpoint,
                        io.fast_playback(),
                        u16::from_le_bytes([frame[22], frame[23]]),
                        frame.len(),
                        now,
                    );
                }
                if frame[0] == 0x88
                    && io.policy().wake_recovery
                    && self.delivery == ControllerDelivery::HostManaged
                {
                    let cycle = self.recovery.cycle();
                    self.route.submitted(now, cycle, stream);
                    if multiple
                        && !split
                        && self.route.confirmed
                        && let Some(period) = cycle
                        && keepalive_ack
                    {
                        self.route.keepalive_sent(now, period);
                    }
                }
                // A queued second copy can race a delayed response to the
                // first. Change the live rate only on its own matching ACK,
                // or when the driver explicitly rejected the original rate.
                self.identify_probe = probe.filter(|_| rate == Some(Tx::DriverRate));
                if self.identify_probe.is_none() {
                    self.tx = rate;
                }
                if identify && self.identify_sent.is_none() {
                    self.identify_sent = self.tx;
                }
                // A successful U-APSD submission still needs the next
                // controller trigger before the AP can be torn down.
                self.awaiting_trigger = self.delivery == ControllerDelivery::DriverUapsd;
                if frame[0] == 0xc8 {
                    self.last_empty = Some(now);
                }
                if frame[0] == 0xc8 && self.next_empty.is_some() {
                    self.next_empty = Some(
                        now + if self.setup {
                            EMPTY_INTERVAL
                        } else {
                            self.play.interval()
                        },
                    );
                }
                if self.key.is_none()
                    && frame
                        .get(26..)
                        .is_some_and(|body| matches!(body, [5, SYSTEM, _, 1, 0]))
                {
                    self.start_sent = true;
                }
                if let Some(cmd) = &command {
                    cmd.delivery.submitted(now);
                    if let Some(rumble) = &mut self.shared_rumble {
                        rumble.submitted(cmd, now, combined.is_some());
                    }
                }
                if let Some((index, _)) = combined {
                    self.last_render = Some(now);
                    let other = self.pending.get_mut().remove(index).unwrap();
                    other.delivery.submitted(now);
                    if matches!(other.kind, CommandKind::Rumble { .. })
                        || command
                            .as_ref()
                            .is_some_and(|c| matches!(c.kind, CommandKind::Rumble { .. }))
                    {
                        self.audio.get_mut().with_rumble += 1;
                    }
                    self.audio.get_mut().submitted += 1;
                } else if command
                    .as_ref()
                    .is_some_and(|c| c.audio_endpoint().is_some())
                {
                    self.last_render = Some(now);
                    self.audio.get_mut().submitted += 1;
                }
                Ok(())
            }
            // The monitor can fit the original periods but refuse the pair.
            // Neither command left the socket. Keep both in their original order.
            Err(e)
                if combined.is_some()
                    && (e.raw_os_error() == Some(nix::libc::EMSGSIZE)
                        || super::unsupported(&e)) =>
            {
                self.audio_frame_limit = frame.len() - 1;
                self.pending.get_mut().push_front(command.unwrap());
                Ok(())
            }
            // A size refusal is permanent for this monitor. Discard just
            // the oversized render periods without losing input or spending
            // every subsequent wake on the same failed write.
            Err(e)
                if e.raw_os_error() == Some(nix::libc::EMSGSIZE)
                    && let Some(cmd) = &command
                    && matches!(cmd.kind, CommandKind::Audio { .. }) =>
            {
                self.audio_frame_limit = cmd.wire_len() - 1;
                self.audio.get_mut().oversized += 1;
                eprintln!(
                    "Wi-Fi rejected a {}-byte headset audio frame: {e}",
                    cmd.wire_len()
                );
                Ok(())
            }
            // A permanent refusal of one expansion's output cannot be
            // repaired by tearing down the primary controller. Keep radio
            // loss and transient backpressure on their usual paths.
            Err(e)
                if (super::unsupported(&e) || e.raw_os_error() == Some(nix::libc::EMSGSIZE))
                    && let Some(cmd) = &command
                    && cmd.endpoint != 0 =>
            {
                self.isolate_accessory(&mut self.pending.borrow_mut(), cmd.endpoint);
                Ok(())
            }
            // Only a post-setup empty reply is optional. An explicit
            // refusal applies to this association, never to queued commands.
            Err(e) if command.is_none() && !self.setup && super::unsupported(&e) => {
                self.skip_empty = true;
                eprintln!(
                    "Wi-Fi driver rejected an empty reply. Skipping these replies for this controller until reconnect."
                );
                Ok(())
            }
            // A refused data frame cannot be skipped or replayed. Retire
            // this link like a full queue and keep the other players live.
            Err(e) if multiple && super::unsupported(&e) => {
                self.tx_failure
                    .set(Some("Wi-Fi driver refused a controller frame"));
                self.pending.get_mut().clear();
                Ok(())
            }
            // The nonblocking socket can reject a submission under load.
            // Keep the command for the next poll. An empty response expires
            // with this window. Neither should interrupt fresh input.
            Err(e) if tx_rejected(&e) => {
                self.interrupt_recovery(now);
                if let Some(cmd) = command {
                    self.pending.get_mut().push_front(cmd);
                }
                Ok(())
            }
            other => other,
        }
    }

    pub(super) fn queue(&self, ap: Mac, secure: bool, data: &[u8]) -> io::Result<()> {
        self.enqueue(ap, secure, data, Delivery::Ordinary, Instant::now())
    }

    fn isolate_accessory(&self, pending: &mut VecDeque<Command>, endpoint: u8) {
        debug_assert!((1..=7).contains(&endpoint));
        self.failed_accessories
            .update(|mask| mask | (1 << endpoint));
        pending.retain(|c| c.endpoint != endpoint);
    }

    #[cfg(test)]
    pub(super) fn queue_at(
        &self,
        ap: Mac,
        secure: bool,
        data: &[u8],
        now: Instant,
    ) -> io::Result<()> {
        self.enqueue(ap, secure, data, Delivery::Ordinary, now)
    }

    pub(super) fn enqueue(
        &self,
        ap: Mac,
        secure: bool,
        data: &[u8],
        delivery: Delivery,
        now: Instant,
    ) -> io::Result<()> {
        if self.tx_failure.get().is_some() {
            return Ok(());
        }
        let endpoint = if secure && !self.setup {
            data.get(1).copied().unwrap_or(0) & 7
        } else {
            0
        };
        if self.failed_accessories.get() & (1 << endpoint) != 0 {
            return Ok(());
        }
        let mut pending = self.pending.borrow_mut();
        // GIP's retry clock starts when it submits a fragment. If the pad
        // misses several wake windows, the original can still be queued.
        // Keep its place, and allow normal retries once it has left the queue.
        if !secure
            && matches!(data, [6, ..])
            && pending.iter().any(|cmd| {
                matches!(&cmd.frame, Outbound::Ready(frame)
                    if !cmd.protected() && frame.get(26..) == Some(data))
            })
        {
            return Ok(());
        }
        let identify = matches!(data, [4, SYSTEM, _, 0]);
        // Primary controls can share the active stream's next period.
        let depth = self.stereo.depth(
            if endpoint == 0 {
                self.stereo.endpoint()
            } else {
                endpoint
            },
            now,
        );
        // A control can pass queued PCM on a shared radio. Never let a
        // leftover period reach the headset after its STOP.
        if secure && matches!(data, [5, flags, _, 1, 1] if flags & !7 == SYSTEM) {
            let before = pending.len();
            pending.retain(|c| c.audio_endpoint() != Some(endpoint));
            self.audio.update(|mut stats| {
                stats.superseded += (before - pending.len()) as u64;
                stats
            });
        }
        let kind = match *data {
            // Unfragmented request, host transfer terminator or Security
            // Complete. A delivery ACK alone cannot replace the reply.
            [6, 0x30 | 0xa0, _, _, ..] | [6, SYSTEM, _, 2, 1, 0] if !secure => {
                CommandKind::SecurityRequest
            }
            // Only the latest unsent negotiation round is useful. In
            // particular, a late format response must cancel an unsent
            // probe before START, and timeout must leave just the Pause.
            [5, flags, _, 1, 0 | 1] if endpoint != 0 && flags & !7 == SYSTEM => {
                pending.retain(|c| {
                    c.endpoint != endpoint
                        || !matches!(
                            c.kind,
                            CommandKind::AccessoryPower | CommandKind::AudioFormat
                        )
                });
                CommandKind::AccessoryPower
            }
            [8, flags, _, 2, 1, 4 | 5] | [8, flags, _, 3, 2, _, _]
                if endpoint != 0 && flags & !7 == SYSTEM =>
            {
                CommandKind::AudioFormat
            }
            [0x60, flags, _, _, ..] if secure && flags & !7 == SYSTEM => {
                let endpoint = flags & 7;
                let stereo_start = crate::gip::Frame::decode(data).and_then(|(frame, rest)| {
                    (!self.setup
                        && endpoint != 0
                        && rest.is_empty()
                        && crate::audio::is_48khz_stereo_period(frame.payload.len()))
                    .then_some(data.len() - frame.payload.len())
                });
                let periods = if stereo_start.is_some() {
                    depth
                } else {
                    RENDER_PERIODS
                };
                CommandKind::Audio {
                    endpoint,
                    stereo_start,
                    join: None,
                    expires: now + periods * crate::audio::INTERVAL,
                }
            }
            // A full gamepad motor update replaces all earlier levels,
            // including a failed submission still awaiting a wake window.
            // A stop never expires. Other endpoints keep their own output.
            [9, flags, _, 9, 0, 15, a, b, c, d, length, delay, repeats]
                if secure && flags & !(7 | crate::gip::ACME) == 0 =>
            {
                let endpoint = flags & 7;
                pending.retain(|cmd| !matches!(cmd.kind, CommandKind::Rumble { endpoint: other, .. } if other == endpoint));
                let expires = (length != 0).then(|| {
                    let ticks = (u64::from(length) + u64::from(delay)) * (1 + u64::from(repeats));
                    now + Duration::from_millis(ticks * crate::gamepad::RUMBLE_TICK_MS)
                });
                // Only plain, continuous primary motor pulses can overlap.
                // Preserve short taps, timed patterns and ACK requests.
                let levels = [a, b, c, d];
                let steady = (!self.setup
                    && flags == 0
                    && delay == 0
                    && repeats == 0
                    && (8..=20).contains(&length)
                    && levels != [0; 4])
                    .then_some(levels);
                CommandKind::Rumble {
                    endpoint,
                    expires,
                    steady,
                    held: false,
                }
            }
            [
                1,
                SYSTEM,
                sequence,
                9,
                0,
                command @ (4 | 6 | crate::gip::EXTENDED),
                SYSTEM,
                ..,
                lo,
                hi,
            ] if data.len() == 13 => {
                // Only one fragmented transfer can make progress per endpoint.
                // Retire stale offsets, but preserve completed ACKs for other
                // messages. Append in packet-number order with a fresh nonce.
                let partial = lo != 0 || hi != 0;
                pending.retain(|c| {
                    !matches!(c.kind,
                        CommandKind::SetupAck { command: cmd, sequence: seq, partial: unfinished }
                            if cmd == command && (seq == sequence || partial && unfinished)
                    )
                });
                CommandKind::SetupAck {
                    command,
                    sequence,
                    partial,
                }
            }
            [
                1,
                SYSTEM,
                seq,
                9,
                0,
                crate::gip::KEEPALIVE,
                SYSTEM,
                1,
                0,
                0,
                0,
                0,
                0,
            ] if secure && self.route.enabled && !self.setup => {
                // A retry can arrive in the wake that will transmit the
                // original ACK. Never queue another copy behind it.
                let kind = CommandKind::KeepaliveAck(seq);
                if pending.iter().any(|cmd| cmd.kind == kind) {
                    return Ok(());
                }
                kind
            }
            [crate::gip::EXTENDED, 0x30, _, 1, 0] if secure => {
                // The timer can fire without a wake. Keep only one outstanding query.
                if pending
                    .iter()
                    .any(|c| c.kind == CommandKind::GetCapabilities)
                {
                    return Ok(());
                }
                CommandKind::GetCapabilities
            }
            [5, SYSTEM, _, 1, crate::gip::FULL_POWER] if secure => CommandKind::FullPower,
            [5, SYSTEM, _, 1, state @ (0 | 1)] if secure => {
                // Each protected metadata retry starts with Pause. Replace
                // any unfinished round before queuing Pause/Start/Identify.
                if state == 1 && self.setup {
                    Command::retire_discovery(&mut pending);
                }
                CommandKind::PauseOrStart { pause: state == 1 }
            }
            _ if identify => {
                // Plain discovery starts at Identify, without a preceding Pause.
                if !secure {
                    Command::retire_discovery(&mut pending);
                }
                CommandKind::Identify
            }
            _ => CommandKind::Other,
        };
        // Once a stream message is waiting for a wake, commands behind it
        // must also get their packet numbers at dispatch, in delivery order.
        let live = secure
            && !self.setup
            && (matches!(
                kind,
                CommandKind::Audio { .. } | CommandKind::Rumble { .. } | CommandKind::FullPower
            ) || pending
                .iter()
                .any(|c| matches!(c.frame, Outbound::Live { .. })));
        let build = || {
            if live {
                if self.key.is_none() {
                    return Err(io::Error::other("missing Wi-Fi link key"));
                }
                Ok(Outbound::Live {
                    ap,
                    data: data.to_vec(),
                })
            } else {
                self.encode(ap, secure, data).map(Outbound::Ready)
            }
        };
        let command = Command {
            frame: build()?,
            endpoint,
            delivery,
            kind,
        };
        while let Some(i) = command.displaced_period(&pending, self.audio_frame_limit, depth) {
            Command::skip_period(&mut pending, i, &self.stereo);
            self.replaced_render.set(Some(now));
            self.audio.update(|mut a| {
                a.superseded += 1;
                a
            });
        }
        // Control commands can reclaim every slot, including both copies
        // of Identify. Never displace a control command to admit audio.
        let slots = 1 + usize::from(identify);
        while pending.len() + slots > MAX_PENDING {
            if command.audio_endpoint().is_some() {
                self.audio.update(|mut a| {
                    a.queue_full += 1;
                    a
                });
                return Ok(());
            }
            let Some(i) = pending
                .iter()
                .position(|c| matches!(c.kind, CommandKind::Audio { .. }))
            else {
                // Attribute an overflow to the backed-up expansion, even
                // when it is the primary's next ACK that needs the space.
                let mut counts = [0u8; 8];
                for c in pending.iter() {
                    counts[usize::from(c.endpoint)] += 1;
                }
                counts[usize::from(endpoint)] += 1;
                if let Some(index) = (1..=7)
                    .filter(|&i| counts[i] != 0)
                    .max_by_key(|&i| counts[i])
                {
                    self.isolate_accessory(&mut pending, index as u8);
                    if index == usize::from(endpoint) {
                        return Ok(());
                    }
                    continue;
                }
                // Only a backlog of primary commands retires the link.
                self.tx_failure
                    .set(Some("Wi-Fi controller transmit queue full"));
                pending.clear();
                return Ok(());
            };
            pending.remove(i);
            self.audio.update(|mut a| {
                a.queue_full += 1;
                a
            });
        }

        // Only primary Identify gets a second wake window. Seal both
        // copies in order with distinct packet numbers. A response
        // cancels the second copy without reclaiming its number.
        let retry = identify.then(build).transpose()?;
        pending.push_back(command);
        if let Some(frame) = retry {
            pending.push_back(Command {
                frame,
                endpoint,
                kind: CommandKind::IdentifyRetry(data[2]),
                delivery: Delivery::Ordinary,
            });
        }
        Ok(())
    }
}
