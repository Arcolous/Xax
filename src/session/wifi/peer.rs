//! Per-controller command queue, sequencing and delivery on wake windows.
use super::calibration::{Meter, Play};
use super::diagnose::SetupCommand;
use super::{Air, ControllerDelivery, Mac, adaptive::Tx, ccmp, timing, tx_rejected, wire};
use crate::gip::SYSTEM;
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
    pub(super) more_data: bool,
    pub(super) series_wakes: bool,
    wake_reply: Option<Instant>,
    pub(super) next_empty: Option<Instant>,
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
    pub(super) tx_failure: Cell<Option<&'static str>>,
    pub(super) key: Option<ccmp::Key>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum EncryptionReply {
    Unsent,
    AwaitingAck(u64),
    Closed,
}

pub(super) struct Command {
    pub(super) frame: Outbound,
    kind: CommandKind,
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
    Audio {
        endpoint: u8,
        expires: Instant,
    },
    Rumble {
        endpoint: u8,
        expires: Option<Instant>,
    },
    SetupAck {
        command: u8,
        sequence: u8,
        partial: bool,
    },
    SecurityRequest,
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
        let Outbound::Live { data, .. } = &self.frame else {
            return false;
        };
        matches!(
            self.kind,
            CommandKind::Audio {
                endpoint: 1..=7,
                ..
            }
        ) && crate::gip::Frame::decode(data).is_some_and(|(frame, rest)| {
            rest.is_empty() && crate::audio::is_48khz_stereo_period(frame.payload.len())
        })
    }

    fn gamepad_rumble(&self) -> bool {
        matches!(self.kind, CommandKind::Rumble { endpoint: 0, .. })
            && matches!(self.frame, Outbound::Live { .. })
    }

    // A missed 8 ms wake can leave the third render just ahead of the
    // next poll. Keep all three within the existing 24 ms deadline only
    // for one stereo stream. A motor update can share the first wake.
    fn stereo_run(&self, pending: &VecDeque<Self>, first: &Self, limit: usize) -> bool {
        let mut periods = 0;
        pending.iter().chain([self]).all(|cmd| {
            if cmd.gamepad_rumble() {
                return first.fits_with(cmd, limit);
            }
            periods += 1;
            periods <= 3 && cmd.audio_endpoint() == first.audio_endpoint() && cmd.stereo()
        })
    }

    // With unrelated commands queued, retain the newest period for
    // each endpoint so a control reply never waits behind a stream.
    fn displaced_period(&self, pending: &VecDeque<Self>, limit: usize) -> Option<usize> {
        if pending.len() < 2 {
            return None;
        }
        let mut oldest = [None::<usize>; 8];
        for (i, cmd) in pending.iter().chain([self]).enumerate() {
            let Some(ep) = cmd.audio_endpoint() else {
                continue;
            };
            if let Some(previous) = oldest[ep as usize].replace(i) {
                return (!self.stereo_run(pending, &pending[previous], limit)).then_some(previous);
            }
        }
        None
    }

    fn fits_with(&self, other: &Self, limit: usize) -> bool {
        self.wire_len() + other.wire_len() - PROTECTED_OVERHEAD <= limit
    }

    // A wake can carry both messages. The controller accepts motor levels
    // after a complete stereo period. Motor-first playback crackles. Never
    // reach past a control command, another endpoint or a setup exchange.
    fn combined(&self, pending: &VecDeque<Self>, limit: usize) -> Option<(usize, Vec<u8>)> {
        let next = pending.front()?;
        let (index, audio, motor) = if self.gamepad_rumble() && next.stereo() {
            (0, next, self)
        } else if self.stereo() {
            let (index, motor) = pending
                .iter()
                .enumerate()
                .find(|(_, cmd)| cmd.audio_endpoint() != self.audio_endpoint() || !cmd.stereo())?;
            if !motor.gamepad_rumble() {
                return None;
            }
            (index, self, motor)
        } else {
            return None;
        };
        let (Outbound::Live { data: render, .. }, Outbound::Live { data: levels, .. }) =
            (&audio.frame, &motor.frame)
        else {
            return None;
        };
        audio
            .fits_with(motor, limit)
            .then(|| (index, [render.as_slice(), levels].concat()))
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

// After about ten seconds at rest the Series switches from 8 ms to
// 65 ms polls. Its first reports can still be 64 ms apart. The MT7922
// took 5–6 ms to put an injected null on air. Sending at 59.5 ms often
// put it just *before* the next uplink. Aim just after that uplink.
const SERIES_IDLE_REPLY: Duration = Duration::from_micros(60_300);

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
            more_data: false,
            series_wakes: false,
            wake_reply: None,
            next_empty: None,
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
            tx_failure: Cell::new(None),
            key: None,
        }
    }

    // Summarize evidence already collected during setup. A successful
    // submission alone cannot establish that the controller heard us.
    pub(super) fn setup_stage(&self) -> &'static str {
        if self.key.is_some() {
            "installed link key"
        } else if self.start_sent {
            "submitted START"
        } else if self.last_setup_seq.iter().any(Option::is_some) {
            "received setup data"
        } else if self.polls != 0 {
            "received QoS polls without setup data"
        } else {
            "submitted association reply without receiving polls or setup data"
        }
    }

    pub(super) fn finish_setup(&mut self, connected: bool) {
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
            let capabilities = self.key.is_some() && frame.is_capabilities_reply();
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
        self.transmit_at(io, frame, self.driver_rate(io))
    }

    fn transmit_at(&self, io: &impl Air, frame: &mut [u8], driver_rate: bool) -> io::Result<()> {
        let seq = self.sequence.get();
        frame[22..24].copy_from_slice(&seq.to_le_bytes());
        if self.series_wakes
            && frame[0] == 0xc8
            && let Ok(null) = (&*frame).try_into()
        {
            io.transmit_null_once(null, self.setup)?;
        } else {
            io.transmit(frame, self.setup, driver_rate)?;
        }
        self.sequence.set(seq.wrapping_add(0x10));
        Ok(())
    }

    pub(super) fn shutdown_pending(&self) -> bool {
        self.awaiting_trigger || !self.pending.borrow().is_empty()
    }

    pub(super) fn slow_series_wake(&self, now: Instant) -> bool {
        self.series_wakes
            && !self.setup
            && (48..=80).contains(&now.saturating_duration_since(self.last_seen).as_millis())
    }

    // A timer is never a receive event. It cannot renew last_seen, grant
    // a command window or cause another timer to be armed.
    pub(super) fn wake_timeout(
        &mut self,
        io: &impl Air,
        now: Instant,
        timeout: Duration,
    ) -> io::Result<Duration> {
        let Some(due) = self.wake_reply else {
            return Ok(timeout);
        };
        if now < due {
            // poll(2) truncates fractional milliseconds.
            return Ok(timeout.min((due - now).max(Duration::from_millis(1))));
        }
        self.wake_reply = None;
        if now - due < Duration::from_millis(3)
            && !self.skip_empty
            && self.tx_failure.get().is_none()
            && self.pending.get_mut().is_empty()
        {
            let mut null = self.null;
            match self.transmit(io, &mut null) {
                Err(e) if tx_rejected(&e) => (),
                Err(e) if super::unsupported(&e) => self.skip_empty = true,
                result => result?,
            }
        }
        Ok(timeout)
    }

    pub(super) fn respond(
        &mut self,
        io: &impl Air,
        now: Instant,
        multiple: bool,
        split: bool,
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
        // A new wake supersedes any prediction for the previous one.
        self.wake_reply =
            (self.slow_series_wake(now) && !self.skip_empty).then(|| now + SERIES_IDLE_REPLY);
        self.last_seen = now;
        if let Some(meter) = &mut self.meter {
            meter.wake(now);
        }
        self.awaiting_trigger = false;
        let pending = self.pending.get_mut();
        // Check both components before combining them. A stop has no expiry.
        pending.retain(|command| match command.kind {
            CommandKind::Rumble {
                expires: Some(end), ..
            } => now < end,
            CommandKind::Audio { expires, .. } if now >= expires => {
                self.audio.get_mut().expired += 1;
                false
            }
            CommandKind::Audio { .. } if command.wire_len() > self.audio_frame_limit => {
                self.audio.get_mut().oversized += 1;
                false
            }
            _ => true,
        });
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
        let mut command = pending.pop_front();
        // The Series re-associates during continuous input when the MT7922
        // leaves seven out of eight wakes unanswered. An old null must
        // never compete with the next wake's command.
        if command.is_none() && (self.skip_empty || self.next_empty.is_some_and(|due| now < due)) {
            return Ok(());
        }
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
        let combined = command
            .as_ref()
            .and_then(|cmd| cmd.combined(pending, self.audio_frame_limit));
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
        let mut result = self.transmit_at(io, frame, self.choose_rate(rate, io));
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
            result = self.transmit_at(io, frame, driver);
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
                if let Some((index, _)) = combined {
                    self.pending.get_mut().remove(index);
                    self.audio.get_mut().with_rumble += 1;
                    self.audio.get_mut().submitted += 1;
                } else if command
                    .as_ref()
                    .is_some_and(|c| c.audio_endpoint().is_some())
                {
                    self.audio.get_mut().submitted += 1;
                }
                Ok(())
            }
            // The monitor can fit the original periods but refuse the pair.
            // Neither command left the socket. Keep both in their original order.
            Err(e) if e.raw_os_error() == Some(nix::libc::EMSGSIZE) && combined.is_some() => {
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
                if let Some(cmd) = command {
                    self.pending.get_mut().push_front(cmd);
                }
                Ok(())
            }
            other => other,
        }
    }

    pub(super) fn queue(&self, ap: Mac, secure: bool, data: &[u8]) -> io::Result<()> {
        if self.tx_failure.get().is_some() {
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
        let kind = match *data {
            // Unfragmented request, host transfer terminator or Security
            // Complete. A delivery ACK alone cannot replace the reply.
            [6, 0x30 | 0xa0, _, _, ..] | [6, SYSTEM, _, 2, 1, 0] if !secure => {
                CommandKind::SecurityRequest
            }
            [0x60, flags, _, _, ..] if secure && flags & !7 == SYSTEM => {
                let endpoint = flags & 7;
                CommandKind::Audio {
                    endpoint,
                    expires: Instant::now() + 3 * crate::audio::INTERVAL,
                }
            }
            // A full gamepad motor update replaces all earlier levels,
            // including a failed submission still awaiting a wake window.
            // A stop never expires. Other endpoints keep their own output.
            [
                9,
                endpoint @ 0..=15,
                _,
                9,
                0,
                15,
                _,
                _,
                _,
                _,
                length,
                delay,
                repeats,
            ] if secure => {
                pending.retain(|cmd| !matches!(cmd.kind, CommandKind::Rumble { endpoint: other, .. } if other == endpoint));
                let expires = (length != 0).then(|| {
                    let ticks = (u64::from(length) + u64::from(delay)) * (1 + u64::from(repeats));
                    Instant::now() + Duration::from_millis(ticks * crate::gamepad::RUMBLE_TICK_MS)
                });
                CommandKind::Rumble { endpoint, expires }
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
            && (matches!(kind, CommandKind::Audio { .. } | CommandKind::Rumble { .. })
                || pending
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
            kind,
        };
        while let Some(i) = command.displaced_period(&pending, self.audio_frame_limit) {
            pending.remove(i);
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
                // Only a backlog of control commands retires the link.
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
                kind: CommandKind::IdentifyRetry(data[2]),
            });
        }
        Ok(())
    }
}
