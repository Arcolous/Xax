// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use std::{
    borrow::Cow,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

pub const SYSTEM: u8 = 0x20;
pub const ACME: u8 = 0x10;
pub const EXTENDED: u8 = 0x1e;
pub const EXTENDED_TIMEOUT: Duration = Duration::from_millis(300);
// A maximum-length reply takes about ten seconds at one fragment per
// 8 ms wake. Retain an overall limit as well as the idle timeout.
pub const TELEMETRY_LIMIT: Duration = Duration::from_secs(30);
pub const KEEPALIVE: u8 = 0x1f;
// Set Device State (0x05) payload that resets the wireless idle timer.
pub const FULL_POWER: u8 = 3;
const INITIAL: u8 = 0x40;
const FRAGMENT: u8 = 0x80;
const ACK_INTERVAL: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_secs(1);
const MAX_ACK_RETRIES: u8 = 8;

// USB submits synchronously. Wi-Fi can replace, expire or retry a queued
// packet, so these two operations commit only on a successful radio write.
pub enum Delivery {
    Ordinary,
    Motor {
        counter: Arc<AtomicU8>,
        sequence: u8,
    },
    Query {
        expires: Instant,
        sent: Arc<OnceLock<Instant>>,
    },
}

impl Delivery {
    pub fn submitted(&self, now: Instant) {
        match self {
            Self::Motor { counter, sequence } => counter.store(*sequence, Ordering::Relaxed),
            Self::Query { sent, .. } => {
                let _ = sent.set(now);
            }
            Self::Ordinary => {}
        }
    }
}

// MS-GIPUSB 3.1.5.5.2.2. Bit 0 reports recent activity, independently
// of the power state. Event records occupy at least three slots even
// when the controller has fewer events to report.
pub fn valid_extended_status(data: &[u8]) -> bool {
    match data {
        [_, 0 | 1, 0, 0] => true,
        [_, 2 | 3, 0, 0, count @ 1..=5, events @ ..] => {
            matches!(events.len(), 30 | 40 | 50) && usize::from(*count) * 10 <= events.len()
        }
        _ => false,
    }
}

fn security_interval(retries: u8) -> Duration {
    ACK_INTERVAL * (1 << retries.saturating_sub(2).min(3))
}

// A four-byte base-128 field may be padded to make the header length even.
fn length(bytes: &mut &[u8]) -> Option<usize> {
    let mut value = 0;
    for shift in [0, 7, 14, 21] {
        let byte = bytes.split_off_first()?;
        value |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
    pub command: u8,
    pub flags: u8,
    pub sequence: u8,
    tlo: Option<usize>,
    pub payload: &'a [u8],
}
impl<'a> Frame<'a> {
    pub fn decode(data: &'a [u8]) -> Option<(Self, &'a [u8])> {
        let (&[command, flags, sequence], mut bytes) = data.split_first_chunk()?;
        let size = length(&mut bytes)?;
        let tlo = if flags & FRAGMENT != 0 {
            Some(length(&mut bytes)?)
        } else {
            None
        };
        let (payload, rest) = bytes.split_at_checked(size)?;
        Some((
            Self {
                command,
                flags,
                sequence,
                tlo,
                payload,
            },
            rest,
        ))
    }

    pub fn endpoint(self) -> u8 {
        self.flags & 7
    }

    pub fn valid_flags(self) -> bool {
        self.flags & 8 == 0 && (self.flags & INITIAL == 0 || self.tlo.is_some())
    }

    // MS-GIPUSB 3.1.5.6.1.2-3. Count the encoded header (including
    // padding), not the containing packet, which can carry several reports.
    pub fn valid_report(self, wire_len: usize) -> bool {
        match (self.flags & SYSTEM != 0, self.command) {
            (false, 0x20 | 0x26) => !self.is_fragment() && wire_len <= 64,
            (true, 3 | 7) => !self.is_fragment(),
            _ => true,
        }
    }

    // MS-GIPUSB 3.1.5.5.10.1. The primary returns a single successful
    // reply with a 256-bit command map including Get Capabilities itself.
    pub fn capabilities(self) -> Option<&'a [u8; 32]> {
        let [0, 0, bitmap @ ..] = self.payload else {
            return None;
        };
        let map: &[u8; 32] = bitmap.try_into().ok()?;
        (self.command == EXTENDED && self.flags & !ACME == SYSTEM && map[0] & 1 != 0).then_some(map)
    }

    // MS-GIPUSB 3.1.5.5.10.1 omits the bitmap on a nonzero status.
    pub fn capabilities_error(self) -> Option<&'static str> {
        if self.command != EXTENDED || self.flags & !ACME != SYSTEM {
            return None;
        }
        match self.payload {
            [0, 1] => Some("protected gamepad capabilities not supported"),
            [0, 2] => Some("controller not ready for protected gamepad capabilities"),
            [0, 3] => Some("access denied to protected gamepad capabilities"),
            [0, 4] => Some("protected gamepad capabilities command failed"),
            _ => None,
        }
    }

    // Reassembly can acknowledge a fragment even without an explicit request.
    pub fn may_need_ack(self) -> bool {
        self.flags & ACME != 0 || self.tlo.is_some()
    }

    pub fn is_fragment(self) -> bool {
        self.tlo.is_some()
    }

    pub fn starts_message(self) -> bool {
        self.tlo.is_none_or(|total| {
            self.flags & INITIAL != 0
                && (1..=usize::from(u16::MAX)).contains(&total)
                && self.payload.len() <= total
        })
    }
}

pub type Ack = [u8; 13];

#[derive(Clone, Copy, PartialEq, Eq)]
struct MessageId {
    command: u8,
    flags: u8,
    sequence: u8,
}
impl MessageId {
    fn ack(self, received: usize, remaining: usize) -> Ack {
        let mut ack = [
            1,
            SYSTEM | (self.flags & 7),
            self.sequence,
            9,
            0,
            self.command,
            self.flags,
            0,
            0,
            0,
            0,
            0,
            0,
        ];
        ack[7..11].copy_from_slice(&(received as u32).to_le_bytes());
        ack[11..].copy_from_slice(&(remaining as u16).to_le_bytes());
        ack
    }
}

struct Transfer {
    id: MessageId,
    total: usize,
    data: Vec<u8>,
    last_progress: Instant,
    last_ack: Instant,
    retries: u8,
}
impl Transfer {
    fn ack(&mut self, now: Instant) -> Ack {
        self.last_ack = now;
        self.id.ack(self.data.len(), self.total - self.data.len())
    }
}

// Each logical device reassembles its own incoming messages.
// The length bound also fits the remaining-buffer field in a Protocol Control ACK.
#[derive(Default)]
pub struct Receiver {
    transfer: Option<Transfer>,
}

#[derive(Default)]
pub struct Received<'a> {
    pub ack: Option<Ack>,
    pub message: Option<Cow<'a, [u8]>>,
}

pub enum ReceiveTick {
    Idle,
    Ack(Ack),
    Expired {
        command: u8,
        received: usize,
        total: usize,
    },
}

impl Receiver {
    pub fn extended_deadline(&self, sequence: u8) -> Option<Instant> {
        let t = self.transfer.as_ref()?;
        (t.id.command == EXTENDED && t.id.flags == SYSTEM && t.id.sequence == sequence)
            .then_some(t.last_progress + TIMEOUT)
    }

    // A timed-out query must not continue generating ACKs on later wakes.
    pub fn cancel_extended(&mut self) {
        if self
            .transfer
            .as_ref()
            .is_some_and(|t| t.id.command == EXTENDED && t.id.flags == SYSTEM)
        {
            self.transfer = None;
        }
    }

    // Align an acknowledged fragment with a simulated Wi-Fi clock.
    #[cfg(test)]
    pub(crate) fn set_fragment_time(&mut self, at: Instant) {
        let t = self.transfer.as_mut().unwrap();
        assert_eq!(t.last_progress, t.last_ack);
        t.last_progress = at;
        t.last_ack = at;
    }

    // A zero remaining count also occurs on unfragmented messages. Only
    // an outstanding transfer needs another frame to finish reassembly.
    pub fn awaiting_terminator(&self) -> Option<(u8, u8)> {
        let t = self.transfer.as_ref()?;
        (t.id.flags == SYSTEM && t.data.len() == t.total).then_some((t.id.command, t.id.sequence))
    }

    pub fn retrying(&self, command: u8) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(|t| t.id.command == command && t.id.flags == SYSTEM && t.retries != 0)
    }

    // Reuse one otherwise idle Wi-Fi wake after roughly four missing
    // 8 ms intervals. Charge the normal retry budget. Even a full buffer
    // still needs its matching terminator before it can become a message.
    pub fn retry_on_poll(
        &mut self,
        now: Instant,
        identifying: bool,
        auth_deadline: Option<Instant>,
    ) -> Option<Ack> {
        let t = self.transfer.as_mut()?;
        let deadline = match (t.id.command, t.id.flags) {
            (4, SYSTEM) if identifying => t.last_progress + TIMEOUT,
            (6, SYSTEM) => auth_deadline?,
            _ => return None,
        };
        if t.retries != 0
            || t.data.is_empty()
            || t.last_ack < t.last_progress
            || now >= deadline
            || now.duration_since(t.last_ack) < Duration::from_millis(32)
        {
            return None;
        }
        t.retries = 1;
        Some(t.ack(now))
    }

    pub fn receive<'a>(&mut self, frame: Frame<'a>, now: Instant) -> Received<'a> {
        let mut result = Received::default();
        let id = MessageId {
            command: frame.command,
            flags: frame.flags & (SYSTEM | 7),
            sequence: frame.sequence,
        };
        let requested = frame.flags & ACME != 0;
        let Some(tlo) = frame.tlo else {
            result.ack = requested.then(|| id.ack(frame.payload.len(), 0));
            result.message = Some(Cow::Borrowed(frame.payload));
            return result;
        };
        let first = frame.flags & INITIAL != 0;
        if first {
            if !frame.starts_message() {
                return result;
            }
            // Repeated first fragments must not rewind the contiguous offset.
            if !self
                .transfer
                .as_ref()
                .is_some_and(|t| t.id == id && t.total == tlo)
            {
                self.transfer = Some(Transfer {
                    id,
                    total: tlo,
                    data: Vec::new(),
                    last_progress: now,
                    last_ack: now,
                    retries: 0,
                });
            }
        }
        let Some(t) = self.transfer.as_mut().filter(|t| t.id == id) else {
            return result;
        };
        let offset = if first { 0 } else { tlo };
        if !first && frame.payload.is_empty() && offset == t.total && t.data.len() == t.total {
            result.ack = requested.then(|| t.ack(now));
            result.message = self.transfer.take().map(|t| Cow::Owned(t.data));
            return result;
        }
        if offset == t.data.len()
            && frame.payload.len() <= t.total - offset
            && !frame.payload.is_empty()
        {
            t.data.extend_from_slice(frame.payload);
            t.last_progress = now;
            t.retries = 0;
        }
        if first
            || requested
            || t.data.len() == t.total
            || now.duration_since(t.last_ack) >= ACK_INTERVAL
        {
            result.ack = Some(t.ack(now));
        }
        result
    }

    pub fn tick(&mut self, now: Instant, auth_deadline: Option<Instant>) -> ReceiveTick {
        let Some(t) = self.transfer.as_mut() else {
            return ReceiveTick::Idle;
        };
        // A busy radio can delay replies beyond the normal one-second
        // transfer window. Spread the same eight ACKs over the existing
        // security deadline. Contiguous progress resets the backoff.
        let (deadline, interval) = match auth_deadline {
            Some(due) if t.id.command == 6 && t.id.flags & SYSTEM != 0 => {
                (due, security_interval(t.retries))
            }
            _ => (t.last_progress + TIMEOUT, ACK_INTERVAL),
        };
        if now >= deadline {
            let expired = ReceiveTick::Expired {
                command: t.id.command,
                received: t.data.len(),
                total: t.total,
            };
            self.transfer = None;
            return expired;
        }
        if t.retries < MAX_ACK_RETRIES && now.duration_since(t.last_ack) >= interval {
            t.retries += 1;
            return ReceiveTick::Ack(t.ack(now));
        }
        ReceiveTick::Idle
    }
}

/// Build one GIP message, padding its header to start the payload on an even byte.
pub fn packet(command: u8, flags: u8, sequence: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![command, flags, sequence];
    encode_length(payload.len(), &mut bytes);
    if !bytes.len().is_multiple_of(2) {
        *bytes.last_mut().unwrap() |= 0x80;
        bytes.push(0);
    }
    bytes.extend_from_slice(payload);
    bytes
}

// Command-class MTU, including the variable-length GIP header.
const COMMAND_MTU: usize = 64;

fn encode_length(mut value: usize, bytes: &mut Vec<u8>) {
    while value >= 128 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}

/// A stop-and-wait sender keeps one command fragment in flight per endpoint.
/// Each fragment requests an ACK, so a stalled receiver can bound the next
/// write with RemainingBuffer and request a repeat at its contiguous offset.
pub struct Reliable {
    id: MessageId,
    data: Vec<u8>,
    fragmented: bool,
    paused: bool,
    offset: usize,
    end: usize,
    packet: Vec<u8>,
    sent: Instant,
    progress: Instant,
    retries: u8,
}

impl Reliable {
    pub fn start(
        command: u8,
        flags: u8,
        sequence: u8,
        data: Vec<u8>,
        now: Instant,
    ) -> std::io::Result<Self> {
        if data.len() > u16::MAX.into() {
            return Err(std::io::Error::other("GIP command exceeds receive window"));
        }
        let mut tx = Self {
            id: MessageId {
                command,
                flags,
                sequence,
            },
            fragmented: data.len() + 4 > COMMAND_MTU,
            paused: false,
            data,
            offset: 0,
            end: 0,
            packet: Vec::new(),
            sent: now,
            progress: now,
            retries: 0,
        };
        tx.prepare(usize::MAX, now);
        Ok(tx)
    }

    fn prepare(&mut self, window: usize, now: Instant) {
        self.sent = now;
        let id = self.id;
        if !self.fragmented {
            self.packet = packet(id.command, id.flags | ACME, id.sequence, &self.data);
            self.end = self.data.len();
            return;
        }
        let first = self.offset == 0;
        let done = self.offset == self.data.len();
        let mut tlo = Vec::new();
        encode_length(if first { self.data.len() } else { self.offset }, &mut tlo);
        let header = (4 + tlo.len()).next_multiple_of(2);
        let count = (self.data.len() - self.offset)
            .min(COMMAND_MTU - header)
            .min(window);
        let mut flags = id.flags | FRAGMENT;
        if first {
            flags |= INITIAL;
        }
        if !done {
            flags |= ACME;
        }
        let mut pkt = vec![id.command, flags, id.sequence, count as u8];
        if header > 4 + tlo.len() {
            pkt[3] |= 0x80;
            pkt.push(0);
        }
        self.end = self.offset + count;
        pkt.extend(tlo);
        pkt.extend_from_slice(&self.data[self.offset..self.end]);
        self.packet = pkt;
    }

    pub fn command(&self) -> u8 {
        self.id.command
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.offset, self.data.len())
    }

    pub fn initial_write_completed(&mut self, now: Instant) {
        self.sent = now;
        self.progress = now;
    }

    #[cfg(test)]
    pub fn last_sent(&self) -> Instant {
        self.sent
    }

    pub fn packet(&self) -> &[u8] {
        &self.packet
    }

    pub fn pending_packet(&self) -> Option<&[u8]> {
        (!self.paused).then_some(self.packet())
    }

    pub fn retrying(&self) -> bool {
        self.retries != 0
    }

    pub fn acknowledge(&mut self, sequence: u8, ack: &[u8], now: Instant) -> TxAck {
        let Ok(&[0, command, flags, a, b, c, d, lo, hi]) = <&[u8; 9]>::try_from(ack) else {
            return TxAck::Ignore;
        };
        let next = u32::from_le_bytes([a, b, c, d]) as usize;
        // Identify the message by its system bit and expansion index. Some
        // peers also echo ACME and fragment bits in RefMessageFlags.
        if (sequence, command, flags & (SYSTEM | 0x0f))
            != (self.id.sequence, self.id.command, self.id.flags)
            || next < self.offset
            || next > self.end
        {
            return TxAck::Ignore;
        }
        if next == self.data.len() && !self.fragmented {
            return TxAck::Done;
        }
        let window = u16::from_le_bytes([lo, hi]) as usize;

        if next > self.offset {
            self.progress = now;
            if self.fragmented {
                self.retries = 0;
            }
        }
        self.offset = next;
        self.paused = self.fragmented && next < self.data.len() && window == 0;
        if self.paused {
            return TxAck::Ignore;
        }
        self.prepare(window, now);
        if next == self.data.len() {
            TxAck::CompleteFragment
        } else {
            TxAck::Send
        }
    }

    pub fn tick(&mut self, now: Instant, auth_deadline: Option<Instant>) -> Retry {
        // The controller can take several seconds to answer a short
        // security request. Spread its retries over the same fixed stage
        // as the receive ACKs. Keep independent fragment/window timers.
        let (deadline, interval, limit) = match auth_deadline {
            Some(due) if self.id.command == 6 && self.id.flags == SYSTEM && !self.fragmented => {
                (due, security_interval(self.retries), MAX_ACK_RETRIES)
            }
            _ => (self.progress + TIMEOUT, ACK_INTERVAL, u8::MAX),
        };
        if now >= deadline {
            return Retry::Expired;
        }
        if !self.paused
            && self.retries < limit
            && (self.offset < self.data.len() || !self.fragmented)
            && now.duration_since(self.sent) >= interval
        {
            self.retries += 1;
            self.sent = now;
            return Retry::Send;
        }
        Retry::Wait
    }
}
#[derive(Debug, PartialEq)]
pub enum TxAck {
    Ignore,
    Send,
    CompleteFragment,
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity([u8; 28]);

impl Identity {
    pub fn parse(data: &[u8]) -> Option<Self> {
        Some(Self(data.try_into().ok()?))
    }
    pub fn device_id(self) -> u64 {
        u64::from_le_bytes(*self.0.first_chunk().unwrap())
    }

    pub fn vendor(self) -> u16 {
        u16::from_le_bytes([self.0[8], self.0[9]])
    }
    pub fn product(self) -> u16 {
        u16::from_le_bytes([self.0[10], self.0[11]])
    }
    pub fn original_xbox_one(self) -> bool {
        (self.vendor(), self.product()) == (0x045e, 0x02d1)
    }
    pub fn original_elite(self) -> bool {
        (self.vendor(), self.product()) == (0x045e, 0x02e3)
    }
    pub fn firmware(self) -> [u16; 4] {
        std::array::from_fn(|n| u16::from_le_bytes([self.0[12 + 2 * n], self.0[13 + 2 * n]]))
    }
}

pub struct RequestTimer {
    attempts: u8,
    due: Instant,
}

pub enum Retry {
    Wait,
    Send,
    Expired,
}

impl RequestTimer {
    pub(crate) const INTERVAL: Duration = Duration::from_millis(500);

    pub fn retrying(&self) -> bool {
        self.attempts > 1
    }

    pub fn last_attempt(&self) -> bool {
        self.attempts == 4
    }

    pub fn new(now: Instant) -> Self {
        Self {
            attempts: 1,
            due: now + Self::INTERVAL,
        }
    }

    // Wait for a response without replenishing the retry budget.
    pub fn wait_for_reply(&mut self, now: Instant) {
        self.due = now + Self::INTERVAL;
    }

    // Let fragment ACKs finish an Identify reply before restarting the
    // command stream. A new fragment sequence cannot move this bound.
    pub fn tick_metadata(&mut self, now: Instant, rx: &Receiver) -> Retry {
        if let Some(t) = &rx.transfer
            && t.id.command == 4
            && t.id.flags & SYSTEM != 0
            && !t.data.is_empty()
            && now < self.due + TIMEOUT
        {
            return Retry::Wait;
        }
        self.tick(now)
    }

    pub fn tick(&mut self, now: Instant) -> Retry {
        if now < self.due {
            return Retry::Wait;
        }
        if self.last_attempt() {
            return Retry::Expired;
        }
        self.attempts += 1;
        self.wait_for_reply(now);
        Retry::Send
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_status_requires_the_declared_events_and_complete_slots() {
        for activity in [0, 1] {
            assert!(valid_extended_status(&[0x8b, activity, 0, 0]));
            for slots in 3..=5 {
                for count in 1..=slots {
                    let mut data = vec![0x8b, activity | 2, 0, 0, count];
                    data.resize(5 + 10 * usize::from(count), 0x55);
                    data.resize(5 + 10 * usize::from(slots), 0);
                    assert!(valid_extended_status(&data));
                    assert!(!valid_extended_status(&data[..data.len() - 1]));
                    data.push(0);
                    assert!(!valid_extended_status(&data));
                }
            }
        }
        for data in [
            &[0x80][..],
            &[0x80, 2, 0, 0],
            &[0x80, 4, 0, 0],
            &[0x80, 0, 1, 0],
            &[0x80, 0, 0, 1],
        ] {
            assert!(!valid_extended_status(data));
        }
        for (flags, count, size) in [(0, 3, 35), (2, 0, 35), (2, 2, 25), (2, 4, 35), (3, 6, 65)] {
            let mut data = vec![0x80, flags, 0, 0, count];
            data.resize(size, 0);
            assert!(!valid_extended_status(&data));
        }
    }

    fn receive<'a>(rx: &mut Receiver, bytes: &'a [u8], now: Instant) -> Received<'a> {
        let (frame, rest) = Frame::decode(bytes).unwrap();
        assert!(frame.valid_flags() && rest.is_empty());
        rx.receive(frame, now)
    }

    #[test]
    fn fragments_ack_only_contiguous_data_and_commit_once() {
        let now = Instant::now();
        let mut rx = Receiver::default();
        let first = [4, 0xf2, 73, 0x82, 0, 5, 10, 11];
        let gap = [4, 0xb2, 73, 1, 4, 14];
        let last = [4, 0xa2, 73, 3, 0x82, 0, 12, 13, 14];
        let done = [4, 0xa2, 73, 0, 0x85, 0];
        let initial_ack = [1, 0x22, 73, 9, 0, 4, 0x22, 2, 0, 0, 0, 3, 0];
        assert_eq!(receive(&mut rx, &first, now).ack, Some(initial_ack));
        assert_eq!(receive(&mut rx, &gap, now).ack, Some(initial_ack));
        assert!(receive(&mut rx, &done, now).message.is_none());
        // Foreign sequence or namespace cannot complete the pending transfer.
        for (flags, sequence) in [(0xa2, 72), (0x82, 73), (0xa1, 73)] {
            let mut other = last;
            other[1] = flags;
            other[2] = sequence;
            assert!(receive(&mut rx, &other, now).ack.is_none());
        }
        let full_ack = [1, 0x22, 73, 9, 0, 4, 0x22, 5, 0, 0, 0, 0, 0];
        assert_eq!(receive(&mut rx, &last, now).ack, Some(full_ack));
        assert_eq!(receive(&mut rx, &first, now).ack, Some(full_ack));
        assert_eq!(receive(&mut rx, &last, now).ack, Some(full_ack));
        assert_eq!(
            receive(&mut rx, &done, now).message.as_deref(),
            Some(&[10, 11, 12, 13, 14][..])
        );
        assert!(receive(&mut rx, &done, now).message.is_none());
        assert_eq!(
            receive(&mut rx, &[9, 0x13, 8, 1, 0], now).ack.unwrap()[..7],
            [1, 0x23, 8, 9, 0, 9, 3]
        );
    }

    #[test]
    fn idle_poll_ack_uses_one_retry_per_offset_and_requires_the_terminator() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut rx = Receiver::default();
        let data = vec![7; 186];
        let mut tx = Reliable::start(4, SYSTEM, 2, data.clone(), start).unwrap();
        for (i, offset) in [58, 116, 174, 186].into_iter().enumerate() {
            let ms = 100 * i as u64;
            let result = receive(&mut rx, tx.packet(), at(ms));
            assert!(result.message.is_none());
            let ack = result.ack.unwrap();
            assert_eq!(ack[7], offset);
            assert!(!rx.retrying(4));
            assert_eq!(rx.retry_on_poll(at(ms + 31), true, None), None);
            assert_eq!(rx.retry_on_poll(at(ms + 32), false, None), None);
            assert_eq!(rx.retry_on_poll(at(ms + 32), true, None), Some(ack));
            assert!(rx.retrying(4));
            assert_eq!(rx.retry_on_poll(at(ms + 70), true, None), None);
            assert!(matches!(rx.tick(at(ms + 99), None), ReceiveTick::Idle));
            assert_eq!(
                tx.acknowledge(2, &ack[4..], at(ms + 32)),
                if offset == 186 {
                    TxAck::CompleteFragment
                } else {
                    TxAck::Send
                }
            );
        }
        for n in 1..=7 {
            assert!(matches!(
                rx.tick(at(332 + n * 100), None),
                ReceiveTick::Ack(_)
            ));
        }
        assert!(matches!(rx.tick(at(1132), None), ReceiveTick::Idle));
        assert_eq!(
            receive(&mut rx, tx.packet(), at(1150)).message.as_deref(),
            Some(data.as_slice())
        );
        assert!(!rx.retrying(4));
    }

    #[test]
    fn idle_poll_ack_requires_live_primary_setup() {
        let start = Instant::now();
        let now = start + Duration::from_millis(40);
        let due = start + TIMEOUT;
        for (command, flags, deadline, expected) in [
            (6, SYSTEM, None, false),
            (6, SYSTEM, Some(now), false),
            (6, SYSTEM, Some(due), true),
            (6, SYSTEM | 1, Some(due), false),
            (4, 0, Some(due), false),
            (3, SYSTEM, Some(due), false),
        ] {
            let mut rx = Receiver::default();
            let fragment = [command, flags | 0xd0, 1, 1, 2, 0];
            receive(&mut rx, &fragment, start);
            assert_eq!(rx.retry_on_poll(now, true, deadline).is_some(), expected);
        }
        let mut rx = Receiver::default();
        receive(&mut rx, &[4, 0xf0, 1, 1, 2, 0], start);
        assert!(rx.retry_on_poll(due, true, None).is_none());
    }

    #[test]
    fn delayed_certificate_tail_uses_the_existing_ack_budget_and_stage_deadline() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let certificate: Vec<u8> = (0..825).map(|n| n as u8).collect();
        let fragment = |offset, end| {
            let mut bytes = vec![
                6,
                if offset == 0 { 0xf0 } else { 0xb0 },
                3,
                (end - offset) as u8,
            ];
            encode_length(if offset == 0 { 825 } else { offset }, &mut bytes);
            bytes.extend(&certificate[offset..end]);
            bytes
        };
        // The last 82 bytes of a real 825-byte transfer went missing.
        let mut rx = Receiver::default();
        let mut offset = 0;
        for end in [
            58, 116, 174, 232, 285, 343, 401, 459, 517, 569, 627, 685, 743,
        ] {
            receive(&mut rx, &fragment(offset, end), start);
            offset = end;
        }
        let mut retries = Vec::new();
        for ms in (100..=3500).step_by(100) {
            match rx.tick(at(ms), Some(at(4000))) {
                ReceiveTick::Ack(ack) => {
                    assert_eq!(&ack[7..], [0xe7, 2, 0, 0, 82, 0]);
                    retries.push(ms);
                }
                ReceiveTick::Idle => {}
                _ => panic!("discarded an active certificate"),
            }
        }
        assert_eq!(retries, [100, 200, 300, 500, 900, 1700, 2500, 3300]);
        receive(&mut rx, &fragment(743, 801), at(3510));
        assert!(matches!(
            rx.tick(at(3610), Some(at(4000))),
            ReceiveTick::Ack(_)
        ));
        receive(&mut rx, &fragment(801, 825), at(3650));
        let done = fragment(825, 825);
        assert_eq!(
            receive(&mut rx, &done, at(3700)).message.as_deref(),
            Some(&certificate[..])
        );
        assert!(receive(&mut rx, &done, at(3710)).message.is_none());

        // Progress on a restarted transfer cannot move the hard deadline.
        receive(&mut rx, &fragment(0, 58), at(3950));
        assert!(matches!(
            rx.tick(at(4000), Some(at(4000))),
            ReceiveTick::Expired {
                command: 6,
                received: 58,
                total: 825
            }
        ));
        assert!(rx.transfer.is_none());
    }

    #[test]
    fn metadata_fragments_cannot_keep_a_request_alive_indefinitely() {
        let mut rx = Receiver::default();
        let mut request = RequestTimer::new(Instant::now());
        for attempt in 1..=4 {
            let due = request.due;
            let first = [4, 0xf0, attempt, 1, 2, 0];
            receive(&mut rx, &first, due);
            assert!(matches!(request.tick_metadata(due, &rx), Retry::Wait));
            let limit = due + TIMEOUT;
            receive(&mut rx, &[4, 0xf0, 99, 1, 2, 0], limit - ACK_INTERVAL);
            let action = request.tick_metadata(limit, &rx);
            if attempt == 4 {
                assert!(matches!(action, Retry::Expired));
            } else {
                assert!(matches!(action, Retry::Send));
            }
        }
    }

    #[test]
    fn incomplete_transfers_have_bounded_retries_and_storage() {
        let now = Instant::now();
        let mut rx = Receiver::default();
        assert!(
            receive(&mut rx, &[4, 0xf0, 1, 1, 0x80, 0x80, 4, 0], now)
                .ack
                .is_none()
        );
        assert!(rx.transfer.is_none());
        receive(&mut rx, &[4, 0xf0, 1, 1, 0x80, 1, 0], now);
        assert!(matches!(
            rx.tick(now + Duration::from_millis(99), None),
            ReceiveTick::Idle
        ));
        for n in 1..=8 {
            assert!(matches!(
                rx.tick(now + ACK_INTERVAL * n, None),
                ReceiveTick::Ack(_)
            ));
        }
        assert!(matches!(
            rx.tick(now + ACK_INTERVAL * 9, None),
            ReceiveTick::Idle
        ));
        assert!(matches!(
            rx.tick(now + TIMEOUT, None),
            ReceiveTick::Expired {
                command: 4,
                received: 1,
                total: 128
            }
        ));
        assert!(rx.transfer.is_none());
        assert!(Frame::decode(&[4, 0xf0, 1, 0, 0x80, 0x80, 0x80, 0x80, 0]).is_none());
    }
}

#[cfg(test)]
mod transmit_tests {
    use super::*;

    #[test]
    fn security_request_retries_respect_the_stage_and_keep_other_deadlines() {
        let start = Instant::now();
        let deadline = start + Duration::from_secs(4);
        let mut read = Reliable::start(6, SYSTEM, 2, vec![1; 14], start).unwrap();
        let mut retries = vec![];
        for n in 1..40 {
            let now = start + ACK_INTERVAL * n;
            match read.tick(now, Some(deadline)) {
                Retry::Send => retries.push(n),
                Retry::Wait => {}
                Retry::Expired => panic!("ended a live stage"),
            }
        }
        assert_eq!(retries, [1, 2, 3, 5, 9, 17, 25, 33]);
        assert!(matches!(
            read.tick(deadline, Some(deadline)),
            Retry::Expired
        ));
        for (command, flags, length, due) in [
            (6, SYSTEM, 14, None),
            (6, SYSTEM, 274, Some(deadline)),
            (6, SYSTEM | 1, 14, Some(deadline)),
            (0x4d, 0, 2, Some(deadline)),
        ] {
            let mut tx = Reliable::start(command, flags, 2, vec![1; length], start).unwrap();
            assert!(matches!(tx.tick(start + TIMEOUT, due), Retry::Expired));
        }
    }

    #[test]
    fn full_length_initial_write_preserves_the_retry_window() {
        let start = Instant::now();
        let mut tx = Reliable::start(0x4d, 0, 1, vec![7, 0], start).unwrap();
        let completed = start + TIMEOUT;
        tx.initial_write_completed(completed);
        assert!(matches!(tx.tick(completed, None), Retry::Wait));
        assert!(matches!(
            tx.tick(completed + ACK_INTERVAL, None),
            Retry::Send
        ));
        assert!(matches!(tx.tick(completed + TIMEOUT, None), Retry::Expired));
    }

    #[test]
    fn controller_ack_flags_and_reliable_round_trip() {
        let now = Instant::now();
        for len in [0, 58, 60, 61, 128, 825, 16389, 65535] {
            let data = (0..len).map(|n| n as u8).collect::<Vec<_>>();
            let mut tx = Reliable::start(6, SYSTEM | 3, 237, data.clone(), now).unwrap();
            let mut rx = Receiver::default();
            loop {
                assert!(tx.packet.len() <= COMMAND_MTU);
                let (frame, rest) = Frame::decode(tx.packet()).unwrap();
                assert!(rest.is_empty());
                assert_eq!((tx.packet.len() - frame.payload.len()) % 2, 0);
                let echoed = frame.flags;
                let received = rx.receive(frame, now);
                if let Some(message) = received.message {
                    assert_eq!(&*message, data);
                }
                let Some(mut ack) = received.ack else {
                    break;
                };
                ack[6] = echoed;
                assert_eq!(tx.acknowledge(238, &ack[4..], now), TxAck::Ignore);
                if tx.acknowledge(237, &ack[4..], now) == TxAck::Done {
                    break;
                }
            }
            assert!(rx.transfer.is_none());
        }
        assert!(Reliable::start(6, SYSTEM, 1, vec![0; 65536], now).is_err());
    }

    #[test]
    fn advertised_window_and_lost_completion() {
        let start = Instant::now();
        let mut tx = Reliable::start(6, SYSTEM, 4, vec![0; 70], start).unwrap();
        let id = tx.id;
        assert!(matches!(tx.tick(start + ACK_INTERVAL, None), Retry::Send));
        let ack = id.ack(58, 0);
        assert_eq!(tx.acknowledge(4, &ack[4..], start), TxAck::Ignore);
        assert!(matches!(
            tx.tick(start + ACK_INTERVAL * 2, None),
            Retry::Wait
        ));
        let ack = id.ack(58, 5);
        assert_eq!(tx.acknowledge(4, &ack[4..], start), TxAck::Send);
        assert_eq!(Frame::decode(tx.packet()).unwrap().0.payload.len(), 5);
        assert_eq!(
            tx.acknowledge(4, &id.ack(64, 10)[4..], start),
            TxAck::Ignore
        );
        assert_eq!(tx.acknowledge(4, &id.ack(63, 7)[4..], start), TxAck::Send);
        for _ in 0..2 {
            assert_eq!(
                tx.acknowledge(4, &id.ack(70, 0)[4..], start),
                TxAck::CompleteFragment
            );
        }
        assert!(Frame::decode(tx.packet()).unwrap().0.payload.is_empty());
        assert!(matches!(tx.tick(start + TIMEOUT, None), Retry::Expired));
    }
}
