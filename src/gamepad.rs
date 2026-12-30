// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Xbox One input reports and per-controller uinput devices.
use crate::controls::Controls;
use crate::metadata::{DLI_BYTES, Layout, Paddles, Profile, SHARE_BYTES};
use crate::uinput_ff::Rumble;
use evdev::{
    AbsInfo, AbsoluteAxisCode as Axis, AbsoluteAxisEvent, AttributeSet, BusType, EventSummary,
    FFEffectCode, FFReplay, InputEvent, InputId, KeyCode as Key, KeyEvent, SynchronizationCode,
    SynchronizationEvent, UInputCode, UinputAbsSetup, uinput::VirtualDevice,
};
use std::{
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    time::{Duration, Instant},
};

const BUTTONS: [(u8, Key); 10] = [
    (2, Key::BTN_START),
    (3, Key::BTN_SELECT),
    (4, Key::BTN_SOUTH),
    (5, Key::BTN_EAST),
    (6, Key::BTN_NORTH),
    (7, Key::BTN_WEST),
    (12, Key::BTN_TL),
    (13, Key::BTN_TR),
    (14, Key::BTN_THUMBL),
    (15, Key::BTN_THUMBR),
];

// Linux input-event-codes.h, in Elite P1..P4 order. evdev 0.13 lacks these names.
const GRIPS: [Key; 4] = [
    Key(0x225), // BTN_GRIPR
    Key(0x227), // BTN_GRIPR2
    Key(0x224), // BTN_GRIPL
    Key(0x226), // BTN_GRIPL2
];
const ABS_PROFILE: Axis = Axis(0x21);

fn grip_events(bits: u8, masks: [u8; 4]) -> impl Iterator<Item = InputEvent> {
    GRIPS
        .into_iter()
        .zip(masks)
        .map(move |(key, mask)| *KeyEvent::new(key, i32::from(bits & mask != 0)))
}

fn series_2_events(bits: u8, slot: u8) -> impl Iterator<Item = InputEvent> {
    // Custom slots apply their mappings to the main report. Release held grips.
    let keys = grip_events(if slot == 0 { bits } else { 0 }, [1, 2, 4, 8]);
    // An invalid slot must still release held grips. Keep the last valid axis value.
    keys.chain((slot <= 3).then(|| *AbsoluteAxisEvent::new(ABS_PROFILE, slot.into())))
}

// These messages update independent controls. They can arrive before the
// first main report, so keep only the decoded state needed by uinput.
#[derive(Clone, Copy)]
pub enum AuxiliaryInput {
    Guide(bool),
    Share(bool),
    Paddles(u8, u8),
}

impl AuxiliaryInput {
    pub fn decode(profile: &Profile, command: u8, data: &[u8]) -> Option<Self> {
        match command {
            7 if profile.guide && matches!(data, [0 | 1, 0x5b]) => Some(Self::Guide(data[0] != 0)),
            0x26 if profile.accepts_overflow(data.len()) => {
                Some(Self::Share(data.last_chunk::<SHARE_BYTES>()?.contains(&1)))
            }
            // The first 14 bytes are unmapped controls. Only 0x20 owns them.
            0x0c if profile.paddles == Some(Paddles::Separate)
                && data.len() == crate::metadata::SPLIT_PADDLE_BYTES =>
            {
                Some(Self::Paddles(data[14], data[15]))
            }
            _ => None,
        }
    }

    fn append(self, events: &mut Vec<InputEvent>) {
        match self {
            Self::Guide(down) => events.push(*KeyEvent::new(Key::BTN_MODE, down.into())),
            Self::Share(down) => events.push(*KeyEvent::new(Key::KEY_RECORD, down.into())),
            Self::Paddles(bits, slot) => events.extend(series_2_events(bits, slot)),
        }
    }
}

fn decode_report(
    profile: Profile,
    command: u8,
    d: &[u8],
    events: &mut Vec<InputEvent>,
) -> Option<()> {
    events.clear();
    if matches!(command, 7 | 0x0c | 0x26) {
        AuxiliaryInput::decode(&profile, command, d)?.append(events);
        return Some(());
    }
    if command != 0x20 || !profile.accepts_main_input(d.len()) {
        return None;
    }
    let word = if profile.big_endian {
        u16::from_be_bytes
    } else {
        u16::from_le_bytes
    };
    let buttons = word([d[0], d[1]]);
    let pressed = |bit: u8| i32::from((buttons >> bit) & 1);
    events.extend(
        BUTTONS
            .iter()
            .filter(|&&(bit, _)| bit < 14 || profile.layout == Layout::Gamepad)
            .map(|&(bit, key)| *KeyEvent::new(key, pressed(bit))),
    );
    if profile.share {
        // Locate the map from the actual end, before any DLI timestamp.
        let end = d.len() - if profile.dli { DLI_BYTES } else { 0 };
        let extension = d[..end].last_chunk::<SHARE_BYTES>()?;
        AuxiliaryInput::Share(extension.contains(&1)).append(events);
    }
    match profile.paddles {
        Some(Paddles::Original) => {
            // Mapped and raw controls form one report. Never deliver a partial state.
            let data: &[u8; 29] = d.try_into().ok()?;
            // Compare only buttons so stick or trigger changes don't mute grips.
            let bits = if data[..2] == data[14..16] {
                data[28]
            } else {
                0
            };
            events.extend(grip_events(bits, [2, 8, 1, 4]));
        }
        // A shorter controls-only report cannot update the inline paddle state.
        Some(Paddles::Inline(offset)) if d.len() == profile.input_max => {
            let &[bits, slot] = d.get(offset..)?.first_chunk()?;
            events.extend(series_2_events(bits, slot));
        }
        _ => {}
    }
    if profile.layout == Layout::Gamepad {
        let axis = |pos| word([d[pos], d[pos + 1]]) as i16;
        for (code, val) in [
            (Axis::ABS_X, axis(6)),
            (Axis::ABS_Y, !axis(8)),
            (Axis::ABS_RX, axis(10)),
            (Axis::ABS_RY, !axis(12)),
            (Axis::ABS_Z, word([d[2], d[3]]).min(1023) as i16),
            (Axis::ABS_RZ, word([d[4], d[5]]).min(1023) as i16),
        ] {
            events.push(*AbsoluteAxisEvent::new(code, i32::from(val)));
        }
    }
    events.push(*AbsoluteAxisEvent::new(
        Axis::ABS_HAT0X,
        pressed(11) - pressed(10),
    ));
    events.push(*AbsoluteAxisEvent::new(
        Axis::ABS_HAT0Y,
        pressed(9) - pressed(8),
    ));
    Some(())
}

#[cfg(test)]
pub fn report(profile: Profile, command: u8, d: &[u8]) -> Option<Vec<InputEvent>> {
    let mut events = Vec::new();
    decode_report(profile, command, d, &mut events)?;
    Some(events)
}

pub(super) const RUMBLE_TICK_MS: u64 = 10;
// A lost stop packet must not leave the controller running a long (or
// repeated) effect on its own. Renew sustained rumble halfway through.
const MAX_RUMBLE_MS: u64 = 200;

struct MotorCycle {
    magnitudes: [u16; 2],
    start: Instant,
    replay: FFReplay,
    count: u32,
    gamepad: bool,
    next_write: Option<Instant>,
}

impl MotorCycle {
    fn expired(&self, now: Instant) -> bool {
        let period = u64::from(self.replay.delay) + u64::from(self.replay.length);
        self.replay.length != 0
            && now.duration_since(self.start)
                >= Duration::from_millis(period * u64::from(self.count))
    }

    fn next(&mut self, now: Instant, gain: u16) -> Option<[u8; 9]> {
        if now < self.next_write? {
            return None;
        }
        if gain == 0 || self.magnitudes == [0; 2] || self.expired(now) {
            self.next_write = None;
            return Some(stop_rumble());
        }
        let mut packet = stop_rumble();
        for (level, raw) in packet[4..6].iter_mut().zip(self.magnitudes) {
            *level = (u64::from(raw) * u64::from(gain) * 100 / (65535u64 * 65535)) as u8;
        }
        let mut length = u64::from(self.replay.length);
        let mut delay = u64::from(self.replay.delay);
        let mut count = self.count;
        if self.gamepad && length != 0 {
            // A pulse shorter than one write interval can disappear between
            // polls. Borrow from its delay while preserving the period.
            let extra = RUMBLE_TICK_MS.saturating_sub(length).min(delay);
            length += extra;
            delay -= extra;
            // Merge adjacent pulses before rounding to avoid cumulative drift.
            if delay == 0 {
                length *= u64::from(count);
                count = 1;
            }
        }
        // Only delegate an exact timeline. Gain changes and other timings
        // follow the original Linux deadlines below.
        if now == self.start
            && self.gamepad
            && length != 0
            && (delay + length) * u64::from(count) <= MAX_RUMBLE_MS
            && length.is_multiple_of(RUMBLE_TICK_MS)
            && delay.is_multiple_of(RUMBLE_TICK_MS)
        {
            packet[6] = (length / RUMBLE_TICK_MS) as u8;
            packet[7] = (delay / RUMBLE_TICK_MS) as u8;
            packet[8] = (count - 1) as u8;
            self.next_write = None;
            return Some(packet);
        }

        // Follow the original Linux timeline even if the radio loop missed a tick.
        // A zero length plays until stopped. Class vibration messages latch the levels.
        let elapsed = now.duration_since(self.start).as_millis() as u64;
        let deadline = |ms| self.start + Duration::from_millis(elapsed + ms);
        let phase = if length == 0 {
            elapsed
        } else {
            elapsed % (delay + length)
        };
        if phase < delay {
            self.next_write = Some(deadline(delay - phase));
            return Some(stop_rumble());
        }
        let remaining = (length != 0).then(|| delay + length - phase);
        let wait = if self.gamepad {
            let ms = remaining.unwrap_or(u64::MAX);
            packet[6] = ms.min(MAX_RUMBLE_MS).div_ceil(RUMBLE_TICK_MS) as u8;
            Some(if ms > MAX_RUMBLE_MS {
                MAX_RUMBLE_MS / 2
            } else {
                ms
            })
        } else {
            remaining
        };
        self.next_write = wait.map(deadline);
        Some(packet)
    }
}

const STICK_DEADZONE: i32 = 8000;
const TRIGGER_DEADZONE: i32 = 30;

// Main report axes and buttons for diagnostics and the idle check.
// Guide, Share and paddle events can arrive independently.
#[derive(Default)]
pub(super) struct MainControls {
    buttons: [bool; BUTTONS.len()],
    hat: [i32; 2],
    sticks: [i32; 4],
    triggers: [i32; 2],
}

impl MainControls {
    pub fn changed(&self, old: &Self) -> bool {
        self.buttons != old.buttons
            || self.hat != old.hat
            || self
                .sticks
                .iter()
                .zip(old.sticks)
                .any(|(a, b)| (a - b).abs() > STICK_DEADZONE)
            || self
                .triggers
                .iter()
                .zip(old.triggers)
                .any(|(a, b)| (a - b).abs() > TRIGGER_DEADZONE)
    }
}

// Guide, Share and paddles can arrive independently of the main report.
// Keep the latest decoded value of each control across uinput replacements.
pub(super) struct InputState {
    held: AttributeSet<Key>,
    axes: [Option<i32>; nix::libc::ABS_CNT],
    last: Option<Instant>,
    // Wheel, pedal and flight axes can rest anywhere in their configured range.
    baselines: Vec<i32>,
}

impl InputState {
    fn new() -> Self {
        Self {
            held: AttributeSet::new(),
            axes: [None; nix::libc::ABS_CNT],
            last: None,
            baselines: Vec::new(),
        }
    }

    fn observe(&mut self, events: &[InputEvent], controls: Option<&Controls>, now: Instant) {
        let mut active = false;
        let mut axes = controls.into_iter().flat_map(|c| &c.axes).enumerate();
        for event in events {
            let summary = event.destructure();
            if let EventSummary::AbsoluteAxis(_, code, value) = &summary {
                self.axes[usize::from(code.0)] = Some(*value);
            }
            active |= match summary {
                EventSummary::Key(_, code, value) => {
                    if value == 0 {
                        self.held.remove(code);
                    } else {
                        self.held.insert(code);
                    }
                    value != 0
                }
                EventSummary::AbsoluteAxis(_, Axis::ABS_HAT0X | Axis::ABS_HAT0Y, value) => {
                    value != 0
                }
                EventSummary::AbsoluteAxis(_, _, value) if controls.is_some() => {
                    // Controls::report emits these in configuration order. Compare
                    // with the last significant position so slow motion adds up.
                    let Some((i, field)) = axes.next() else {
                        continue;
                    };
                    if self.baselines.len() == i {
                        self.baselines.push(value);
                    }
                    let moved = (value - self.baselines[i]).abs() > (field.max - field.min) / 32;
                    if moved {
                        self.baselines[i] = value;
                    }
                    moved
                }
                EventSummary::AbsoluteAxis(_, ABS_PROFILE, _) => false,
                EventSummary::AbsoluteAxis(_, Axis::ABS_Z | Axis::ABS_RZ, value) => {
                    value > TRIGGER_DEADZONE
                }
                EventSummary::AbsoluteAxis(_, _, value) => value.abs() > STICK_DEADZONE,
                _ => false,
            };
        }
        if active {
            self.last = Some(now);
        }
    }

    fn recent(&self, now: Instant) -> bool {
        self.last
            .is_some_and(|last| now.duration_since(last) < Duration::from_secs(60))
    }
}

enum Output {
    Uinput(OwnedFd),
    #[cfg(test)]
    Recording(Vec<InputEvent>),
    #[cfg(test)]
    Failed,
}

// Submit the controls and SYN_REPORT together so preemption between writes
// cannot delay publication of a complete report.
fn write_report(dev: &impl AsRawFd, events: &mut Vec<InputEvent>) -> io::Result<()> {
    use nix::{errno::Errno, libc};

    events.push(*SynchronizationEvent::new(
        SynchronizationCode::SYN_REPORT,
        0,
    ));
    let len = size_of_val(events.as_slice());
    loop {
        // evdev::InputEvent is repr(transparent) over Linux input_event.
        // The initialized records stay borrowed for this synchronous write.
        let n = unsafe { libc::write(dev.as_raw_fd(), events.as_ptr().cast(), len) };
        match Errno::result(n) {
            Ok(n) if n as usize == len => return Ok(()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short uinput report",
                ));
            }
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

impl Output {
    fn uinput(&self) -> Option<&OwnedFd> {
        match self {
            Self::Uinput(dev) => Some(dev),
            #[cfg(test)]
            Self::Recording(_) | Self::Failed => None,
        }
    }

    fn emit(&mut self, events: &mut Vec<InputEvent>) -> io::Result<()> {
        match self {
            Self::Uinput(dev) => write_report(dev, events),
            #[cfg(test)]
            Self::Failed => Err(io::Error::from_raw_os_error(nix::libc::ENODEV)),
            #[cfg(test)]
            Self::Recording(recorded) => {
                recorded.extend_from_slice(events);
                Ok(())
            }
        }
    }
}

fn keys(profile: Profile, controls: Option<&Controls>) -> impl Iterator<Item = Key> {
    BUTTONS
        .iter()
        .filter(move |&&(bit, _)| {
            !matches!(
                profile.layout,
                Layout::Chatpad | Layout::Headset | Layout::Unbound
            ) && (bit < 14 || profile.layout == Layout::Gamepad)
        })
        .map(|p| p.1)
        .chain(
            controls
                .into_iter()
                .flat_map(|c| c.buttons.iter().map(|p| p.1)),
        )
        .chain(profile.guide.then_some(Key::BTN_MODE))
        .chain((profile.share || profile.overflow_share).then_some(Key::KEY_RECORD))
        .chain(profile.paddles.into_iter().flat_map(|_| GRIPS))
}

pub struct Pad {
    state: InputState,
    pub profile: Profile,
    pub event_path: Option<String>,
    dev: Output,
    events: Vec<InputEvent>,
    controls: Option<Controls>,
    effect: Option<Rumble>,
    gain: u16,
    cycle: Option<MotorCycle>,
    pub rumble_enabled: bool,
    pub wheel: Option<crate::wheel::Wheel>,
}

// The handle carries the kernel device. Only the uploaded rumble definition
// and gain are needed to interpret a future play request on that device.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Parked {
    profile: Profile,
    event_path: Option<String>,
    gain: u16,
    rumble: Option<Rumble>,
}

impl Parked {
    pub fn resume(self, fd: OwnedFd) -> io::Result<Pad> {
        if self.profile.layout != Layout::Gamepad {
            return Err(io::Error::other("expected a gamepad"));
        }
        crate::set_nonblocking(&fd)?;
        let mut pad = Pad::new(Output::Uinput(fd), self.profile, None, None);
        pad.event_path = self.event_path;
        pad.gain = self.gain;
        pad.rumble_enabled = false;
        pad.effect = self.rumble;
        Ok(pad)
    }
}

impl Pad {
    pub fn parked(&self) -> Parked {
        Parked {
            profile: self.profile,
            event_path: self.event_path.clone(),
            gain: self.gain,
            rumble: self.effect,
        }
    }

    pub fn device_fd(&self) -> io::Result<&OwnedFd> {
        self.dev.uinput().ok_or(io::ErrorKind::InvalidInput.into())
    }

    #[cfg(test)]
    pub fn with_test_fd(profile: Profile, fd: OwnedFd) -> Self {
        Self::new(Output::Uinput(fd), profile, None, None)
    }

    pub fn create(
        slot: u8,
        model: &str,
        nickname: Option<&str>,
        (vendor, product): (u16, u16),
        version: u16,
        profile: Profile,
        controls: Option<Controls>,
    ) -> io::Result<Self> {
        let keys = keys(profile, controls.as_ref()).collect::<AttributeSet<_>>();
        if profile.layout == Layout::Unbound {
            return Err(io::Error::other("unbound GIP device has no input layout"));
        }
        let suffix = match profile.layout {
            Layout::Headset | Layout::Chatpad => " Guide",
            _ => "",
        };
        // evdev's builder reserves two bytes in the 80-byte uinput name.
        let mut name = crate::device_name::linux_name(slot, model, nickname, 78 - suffix.len());
        name.push_str(suffix);
        let mut b = VirtualDevice::builder()?
            .name(&name)
            .input_id(InputId::new(BusType::BUS_USB, vendor, product, version))
            .with_keys(&keys)?;
        let wheel = controls.as_ref().filter(|_| profile.wheel_force).map(|c| {
            crate::wheel::Wheel::new(
                c.force_mask,
                if profile.rumble { c.motors } else { 0 },
                Instant::now(),
            )
        });
        let has_rumble = profile.rumble && controls.as_ref().is_none_or(|c| c.motors != 0);
        if let Some(wheel) = &wheel {
            let mut ff = AttributeSet::new();
            if wheel.mask & 1 != 0 {
                for code in [
                    FFEffectCode::FF_CONSTANT,
                    FFEffectCode::FF_RAMP,
                    FFEffectCode::FF_PERIODIC,
                    FFEffectCode::FF_SINE,
                    FFEffectCode::FF_SQUARE,
                    FFEffectCode::FF_TRIANGLE,
                    FFEffectCode::FF_SAW_UP,
                    FFEffectCode::FF_SAW_DOWN,
                    FFEffectCode::FF_SPRING,
                    FFEffectCode::FF_FRICTION,
                    FFEffectCode::FF_DAMPER,
                    FFEffectCode::FF_INERTIA,
                ] {
                    ff.insert(code)
                }
            }
            // Linux exposes RUMBLE on every PERIODIC device. Claim the callback
            // so ff-core cannot translate rumble into a steering torque. Our
            // upload handler returns EOPNOTSUPP when no vibration motors exist.
            if has_rumble || wheel.mask & 1 != 0 {
                ff.insert(FFEffectCode::FF_RUMBLE)
            }
            if wheel.mask & 1 != 0 || has_rumble {
                ff.insert(FFEffectCode::FF_GAIN);
                b = b
                    .with_ff(&ff)?
                    .with_ff_effects_max(crate::wheel::SLOTS as u32);
            }
        } else if profile.rumble {
            b = b
                .with_ff(&AttributeSet::from_iter([
                    FFEffectCode::FF_RUMBLE,
                    FFEffectCode::FF_GAIN,
                ]))?
                .with_ff_effects_max(1);
        }
        for (axes, info) in [
            (
                &[Axis::ABS_X, Axis::ABS_Y, Axis::ABS_RX, Axis::ABS_RY][..],
                AbsInfo::new(0, -32768, 32767, 16, 128, 0),
            ),
            (
                &[Axis::ABS_Z, Axis::ABS_RZ][..],
                AbsInfo::new(0, 0, 1023, 0, 0, 0),
            ),
            (
                &[Axis::ABS_HAT0X, Axis::ABS_HAT0Y][..],
                AbsInfo::new(0, -1, 1, 0, 0, 0),
            ),
        ] {
            for &a in axes {
                if matches!(
                    profile.layout,
                    Layout::Chatpad | Layout::Headset | Layout::Unbound
                ) {
                    continue;
                }
                if profile.layout != Layout::Gamepad
                    && !matches!(a, Axis::ABS_HAT0X | Axis::ABS_HAT0Y)
                {
                    continue;
                }
                b = b.with_absolute_axis(&UinputAbsSetup::new(a, info))?
            }
        }
        if matches!(
            profile.paddles,
            Some(Paddles::Inline(_) | Paddles::Separate)
        ) {
            b = b.with_absolute_axis(&UinputAbsSetup::new(
                ABS_PROFILE,
                AbsInfo::new(0, 0, 3, 0, 0, 0),
            ))?;
        }
        if let Some(class) = &controls {
            for field in &class.axes {
                b = b.with_absolute_axis(&UinputAbsSetup::new(
                    field.code,
                    AbsInfo::new(0, field.min, field.max, 0, 0, 0),
                ))?;
            }
        }
        let mut dev = b.build()?;
        crate::set_nonblocking(&dev)?;
        let event_path = dev
            .enumerate_dev_nodes_blocking()
            .ok()
            .and_then(|mut nodes| nodes.next()?.ok()?.into_os_string().into_string().ok());
        // evdev builds the device. Own its open file description directly so
        // it can move between radio processes without a second UI_DEV_CREATE.
        let fd = dev.as_fd().try_clone_to_owned()?;
        let mut pad = Self::new(Output::Uinput(fd), profile, controls, wheel);
        pad.event_path = event_path;
        Ok(pad)
    }

    fn new(
        dev: Output,
        profile: Profile,
        controls: Option<Controls>,
        wheel: Option<crate::wheel::Wheel>,
    ) -> Self {
        // Reserve once for every key, the axes, profile and SYN_REPORT.
        let axes = controls.as_ref().map_or(8, |c| c.axes.len() + 2);
        let capacity = keys(profile, controls.as_ref()).count() + axes + 2;
        Self {
            event_path: None,
            state: InputState::new(),
            profile,
            controls,
            dev,
            events: Vec::with_capacity(capacity),
            wheel,
            effect: None,
            gain: u16::MAX,
            cycle: None,
            rumble_enabled: true,
        }
    }

    #[cfg(test)]
    pub fn recording(profile: Profile) -> Self {
        Self::recording_with_controls(profile, None)
    }

    #[cfg(test)]
    pub fn recording_with_controls(profile: Profile, controls: Option<Controls>) -> Self {
        Self::new(Output::Recording(Vec::new()), profile, controls, None)
    }

    pub fn into_recovery(self) -> (Option<Controls>, InputState) {
        (self.controls, self.state)
    }

    pub fn restore(&mut self, state: InputState) -> io::Result<()> {
        self.events.clear();
        self.events
            .extend(state.held.iter().map(|key| *KeyEvent::new(key, 1)));
        for (code, value) in state.axes.iter().enumerate() {
            if let Some(value) = value {
                self.events
                    .push(*AbsoluteAxisEvent::new(Axis(code as u16), *value));
            }
        }
        self.state = state;
        if !self.events.is_empty() {
            self.dev.emit(&mut self.events)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn fail_device(&mut self) {
        self.dev = Output::Failed;
    }

    #[cfg(test)]
    pub fn take_events(&mut self) -> Vec<InputEvent> {
        match &mut self.dev {
            Output::Recording(events) => std::mem::take(events),
            _ => panic!("expected a recording pad"),
        }
    }
    pub fn input(&mut self, command: u8, data: &[u8]) -> io::Result<bool> {
        let events = &mut self.events;
        if decode_report(self.profile, command, data, events).is_some() {
            if command == 0x20
                && let Some(class) = &self.controls
                && class
                    .report(data, self.profile.big_endian, events)
                    .is_none()
            {
                return Ok(false);
            }
            if command == 0x20
                && let Some(w) = &mut self.wheel
                && let Some(class) = &self.controls
                && let Some(field) = class.axes.first()
                && let Some(raw) = data.get(2..4)
            {
                let raw = [raw[0], raw[1]];
                let n = if self.profile.big_endian {
                    u16::from_be_bytes(raw)
                } else {
                    u16::from_le_bytes(raw)
                };
                w.position(
                    (2. * f32::from(n) / field.max as f32 - 1.).clamp(-1., 1.),
                    Instant::now(),
                );
            }
            // Merge only fully validated input, including the update that
            // triggers a rebuild if the write fails.
            self.state
                .observe(events, self.controls.as_ref(), Instant::now());
            self.dev.emit(events)?;
            return Ok(true);
        }
        Ok(false)
    }
    // Keep the uinput handle and uploaded effects, but release every control,
    // including Guide, Share and paddles delivered in separate reports.
    pub fn neutralize(&mut self) -> io::Result<()> {
        debug_assert_eq!(self.profile.layout, Layout::Gamepad);
        let events = &mut self.events;
        events.clear();
        events.extend(keys(self.profile, None).map(|key| *KeyEvent::new(key, 0)));
        for axis in [
            Axis::ABS_X,
            Axis::ABS_Y,
            Axis::ABS_RX,
            Axis::ABS_RY,
            Axis::ABS_Z,
            Axis::ABS_RZ,
            Axis::ABS_HAT0X,
            Axis::ABS_HAT0Y,
        ] {
            events.push(*AbsoluteAxisEvent::new(axis, 0));
        }
        if matches!(
            self.profile.paddles,
            Some(Paddles::Inline(_) | Paddles::Separate)
        ) {
            events.push(*AbsoluteAxisEvent::new(ABS_PROFILE, 0));
        }
        self.state = InputState::new();
        self.dev.emit(events)
    }

    pub fn last_activity(&self) -> Option<Instant> {
        self.state.last
    }
    pub fn main_controls(&self) -> MainControls {
        let value = |axis: Axis| self.state.axes[usize::from(axis.0)].unwrap_or_default();
        MainControls {
            buttons: BUTTONS.map(|(_, key)| self.state.held.contains(key)),
            hat: [Axis::ABS_HAT0X, Axis::ABS_HAT0Y].map(value),
            sticks: [Axis::ABS_X, Axis::ABS_Y, Axis::ABS_RX, Axis::ABS_RY].map(value),
            triggers: [Axis::ABS_Z, Axis::ABS_RZ].map(value),
        }
    }
    pub fn profile_slot(&self) -> Option<u8> {
        self.state.axes[usize::from(ABS_PROFILE.0)].map(|value| value as u8)
    }
    pub fn active(&self, now: Instant) -> bool {
        self.state.recent(now)
    }

    // A held control need not generate repeat reports. A wheel or
    // flight control has no universal resting position.
    pub(crate) fn idle_for_handoff(&self, since: Instant) -> bool {
        self.profile.layout == Layout::Gamepad
            && self.cycle.is_none()
            && self.last_activity().is_none_or(|at| at < since)
            && self.state.held.iter().next().is_none()
            && !self.main_controls().changed(&MainControls::default())
    }

    pub fn auxiliary(&mut self, input: AuxiliaryInput) -> io::Result<()> {
        self.events.clear();
        input.append(&mut self.events);
        self.state.observe(&self.events, None, Instant::now());
        self.dev.emit(&mut self.events)
    }
    pub fn feedback(&mut self, enabled: bool) -> io::Result<Option<[u8; 9]>> {
        #[cfg(test)]
        if matches!(self.dev, Output::Failed) {
            return Err(io::Error::from_raw_os_error(nix::libc::ENODEV));
        }
        let mut events = [InputEvent::new(0, 0, 0); 32];
        let mut count = 0;
        if let Some(dev) = self.dev.uinput() {
            // SAFETY: InputEvent is transparent over Linux input_event. The
            // kernel writes at most this array, in whole input_event records.
            let n = unsafe {
                nix::libc::read(
                    dev.as_raw_fd(),
                    events.as_mut_ptr().cast(),
                    size_of_val(&events),
                )
            };
            match nix::errno::Errno::result(n) {
                Ok(n) if n > 0 && (n as usize).is_multiple_of(size_of::<InputEvent>()) => {
                    count = n as usize / size_of::<InputEvent>();
                }
                Ok(_) => return Err(io::Error::other("short uinput feedback read")),
                Err(nix::errno::Errno::EAGAIN | nix::errno::Errno::EINTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.process_feedback(enabled, events[..count].iter().copied(), Instant::now())
    }

    // A game can replace a playing effect in place (including uploading
    // zero magnitudes) without issuing another play or stop event.
    fn update_playback(&mut self, now: Instant) {
        if let (Some(cycle), Some(effect)) = (&mut self.cycle, self.effect)
            && !cycle.expired(now)
            && (cycle.magnitudes != effect.magnitudes
                || cycle.replay.delay != effect.delay
                || cycle.replay.length != effect.length)
        {
            cycle.magnitudes = effect.magnitudes;
            cycle.replay.delay = effect.delay;
            cycle.replay.length = effect.length;
            cycle.next_write = Some(now);
        }
    }

    fn process_feedback(
        &mut self,
        enabled: bool,
        events: impl IntoIterator<Item = InputEvent>,
        now: Instant,
    ) -> io::Result<Option<[u8; 9]>> {
        // Keep processing uploads and erases while muted. Only a fresh play
        // request may start the motors after unmuting.
        let mut command = None;
        if self.rumble_enabled && !enabled {
            self.cycle = None;
            command = Some(stop_rumble());
        }
        self.rumble_enabled = enabled;
        for e in events {
            match e.destructure() {
                EventSummary::UInput(ev, UInputCode::UI_FF_UPLOAD, _) => {
                    let Some(dev) = self.dev.uinput() else {
                        continue;
                    };
                    crate::uinput_ff::upload(
                        dev,
                        ev.value(),
                        self.wheel.as_mut(),
                        &mut self.effect,
                    )?;
                    self.update_playback(now);
                }
                EventSummary::UInput(ev, UInputCode::UI_FF_ERASE, _) => {
                    let Some(dev) = self.dev.uinput() else {
                        continue;
                    };
                    let Some(id) = crate::uinput_ff::erase(dev, ev.value())? else {
                        continue;
                    };
                    if let Some(w) = &mut self.wheel {
                        w.erase(id);
                        continue;
                    }
                    self.effect = None;
                    self.cycle = None;
                    if enabled {
                        command = Some(stop_rumble());
                    }
                }
                EventSummary::ForceFeedback(_, FFEffectCode::FF_GAIN, v) => {
                    if let Some(w) = &mut self.wheel {
                        w.gain(v)
                    }
                    let gain = v.clamp(0, 65535) as u16;
                    if gain != self.gain
                        && let Some(cycle) = &mut self.cycle
                    {
                        cycle.next_write = Some(now);
                    }
                    self.gain = gain;
                }
                EventSummary::ForceFeedback(_, code, count) if self.wheel.is_some() => {
                    self.wheel.as_mut().unwrap().play(code.0, count, now)
                }
                EventSummary::ForceFeedback(_, code, count) if enabled && code.0 == 0 => {
                    if count <= 0 {
                        self.cycle = None;
                        command = Some(stop_rumble())
                    } else if let Some(effect) = self.effect {
                        self.cycle = Some(MotorCycle {
                            magnitudes: effect.magnitudes,
                            start: now,
                            replay: FFReplay {
                                delay: effect.delay,
                                length: effect.length,
                            },
                            count: count as u32,
                            gamepad: self.profile.layout == Layout::Gamepad,
                            next_write: Some(now),
                        });
                    }
                }
                _ => {}
            }
        }
        if let Some(cycle) = &mut self.cycle {
            if let Some(next) = cycle.next(now, self.gain) {
                command = Some(next);
            }
            // A hardware-timed pulse can still be adjusted before it ends.
            if cycle.next_write.is_none() && cycle.expired(now) {
                self.cycle = None;
            }
        }
        Ok(command)
    }

    pub fn vibration(&self, packet: &[u8; 9]) -> (u8, Vec<u8>) {
        let scale = |v: u8| (u16::from(v) * 255 / 100) as u8;
        let (mut low, mut high) = (scale(packet[4]), scale(packet[5]));
        if self.controls.as_ref().is_some_and(|c| c.motors == 1) {
            low = low.max(high);
            high = 0;
        }
        match self.profile.layout {
            Layout::Arcade => (9, vec![low, high]),
            Layout::Wheel => (10, vec![3, low, high]),
            _ => (9, packet.to_vec()),
        }
    }
}
pub fn stop_rumble() -> [u8; 9] {
    [0, 15, 0, 0, 0, 0, 0, 0, 0]
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use evdev::{Device, FFEffectData, FFEffectKind};

    #[test]
    fn one_write_per_report_includes_the_sync_marker() -> io::Result<()> {
        use std::os::unix::net::UnixDatagram;

        // Each write becomes a distinct datagram, even without /dev/uinput.
        let (writer, reader) = UnixDatagram::pair()?;
        reader.set_nonblocking(true)?;
        const SIZE: usize = size_of::<nix::libc::input_event>();
        let mut bytes = [0xff; 3 * SIZE];
        for value in [1, 0] {
            let mut events = vec![*KeyEvent::new(Key::BTN_SOUTH, value)];
            write_report(&writer, &mut events)?;
            assert_eq!(reader.recv(&mut bytes)?, 2 * SIZE);
            assert_eq!(
                &bytes[SIZE - 8..SIZE - 6],
                &evdev::EventType::KEY.0.to_ne_bytes()
            );
            assert_eq!(&bytes[SIZE - 6..SIZE - 4], &Key::BTN_SOUTH.0.to_ne_bytes());
            assert_eq!(&bytes[SIZE - 4..SIZE], &value.to_ne_bytes());
            assert_eq!(&bytes[SIZE..2 * SIZE], &[0; SIZE]); // EV_SYN / SYN_REPORT
        }
        assert_eq!(
            reader.recv(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    }

    #[test]
    fn rejected_reports_never_leak_partial_controls_into_the_next_write() -> io::Result<()> {
        let mut pad = Pad::recording(original_elite(29));
        let capacity = pad.events.capacity();
        // A truncated Elite report must leave no pending button presses.
        assert!(!pad.input(0x20, &[0xff; 28])?);
        pad.auxiliary(AuxiliaryInput::Guide(true))?;
        assert_eq!(pad.take_events(), [*KeyEvent::new(Key::BTN_MODE, 1)]);
        assert!(pad.input(0x20, &[0; 29])?);
        assert_eq!(
            pad.take_events(),
            report(pad.profile, 0x20, &[0; 29]).unwrap()
        );
        pad.neutralize()?;
        assert!(pad.take_events().iter().all(|event| event.value() == 0));
        assert_eq!(pad.events.capacity(), capacity);
        Ok(())
    }

    #[test]
    fn restored_input_excludes_rejected_reports_and_clears_on_disconnect() -> io::Result<()> {
        let profile = original_elite(29);
        let mut pad = Pad::recording(profile);
        pad.auxiliary(AuxiliaryInput::Guide(true))?;
        assert!(!pad.input(0x20, &[0xff; 28])?);
        let mut replacement = Pad::recording(profile);
        replacement.restore(pad.into_recovery().1)?;
        assert_eq!(
            replacement.take_events(),
            [*KeyEvent::new(Key::BTN_MODE, 1)]
        );

        assert!(replacement.input(0x20, &[0xff; 29])?);
        replacement.neutralize()?;
        let mut fresh = Pad::recording(profile);
        fresh.restore(replacement.into_recovery().1)?;
        assert!(fresh.take_events().is_empty());
        assert!(fresh.last_activity().is_none());
        Ok(())
    }

    #[test]
    fn idle_for_handoff_checks_held_controls_and_short_taps_between_samples() -> io::Result<()> {
        let profile = crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let mut pad = Pad::recording(profile);
        for (offset, value) in [(0, 16), (1, 1), (2, 90), (9, 128)] {
            let before = Instant::now();
            let mut pressed = [0; 14];
            pressed[offset] = value;
            pad.input(0x20, &pressed)?;
            assert!(!pad.idle_for_handoff(before + Duration::from_secs(90)));
            pad.input(0x20, &[0; 14])?;
            assert!(!pad.idle_for_handoff(before));
            assert!(pad.idle_for_handoff(Instant::now() + Duration::from_secs(1)));
        }
        pad.auxiliary(AuxiliaryInput::Guide(true))?;
        assert!(!pad.idle_for_handoff(Instant::now() + Duration::from_secs(90)));
        Ok(())
    }

    #[test]
    fn activity_filters_resting_reports_and_expires_after_last_use() {
        let now = Instant::now();
        let profile = crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let mut activity = InputState::new();
        let mut data = [0; 14];
        data[2] = 12;
        data[6..8].copy_from_slice(&(-3500i16).to_le_bytes());
        let idle = report(profile, 0x20, &data).unwrap();
        activity.observe(&idle, None, now);
        assert!(!activity.recent(now));

        for (offset, value) in [(0, 16), (1, 1), (2, 90), (9, 128)] {
            let mut pressed = data;
            pressed[offset] = value;
            let events = report(profile, 0x20, &pressed).unwrap();
            activity.observe(&events, None, now);
            assert!(activity.recent(now));
            let later = now + Duration::from_secs(50);
            activity.observe(&events, None, later);
            activity.observe(&idle, None, later + Duration::from_secs(59));
            assert!(activity.recent(later + Duration::from_secs(59)));
            assert!(!activity.recent(later + Duration::from_secs(60)));
            activity = InputState::new();
        }
        for key in [Key::BTN_MODE, Key::KEY_RECORD] {
            activity.observe(&[*KeyEvent::new(key, 1)], None, now);
            assert!(activity.recent(now));
            activity = InputState::new();
        }
    }

    #[test]
    fn wheel_activity_accumulates_motion_and_ignores_parked_axes() {
        let now = Instant::now();
        let wheel = Controls::parse(Layout::Wheel, &[10, 8, 8, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        let mut activity = InputState::new();
        for (seconds, position, active) in [
            (0, 512u16, false),
            (1, 532, false),
            (2, 552, true),
            (62, 551, false),
        ] {
            let mut data = [0; 17];
            data[2..4].copy_from_slice(&position.to_le_bytes());
            data[4] = 255;
            let mut events = Vec::new();
            wheel.report(&data, false, &mut events).unwrap();
            let time = now + Duration::from_secs(seconds);
            activity.observe(&events, Some(&wheel), time);
            assert_eq!(activity.recent(time), active);
        }
    }

    fn original_elite(length: u16) -> Profile {
        let blob = crate::metadata::gamepad_example((2, 3), length, false);
        crate::metadata::profile(&blob, (0x045e, 0x02e3), (2, 3)).unwrap()
    }

    #[test]
    fn original_elite_standard_buttons_and_dpad() {
        let profile = original_elite(29);
        let mut data = [0; 29];
        // The raw half deliberately disagrees with every mapped control.
        data[14..28].fill(0xff);
        data[28] = 15;
        for (mask, key) in [
            (0x0004u16, Key::BTN_START),
            (0x0008, Key::BTN_SELECT),
            (0x0010, Key::BTN_SOUTH),
            (0x0020, Key::BTN_EAST),
            (0x0040, Key::BTN_NORTH),
            (0x0080, Key::BTN_WEST),
            (0x1000, Key::BTN_TL),
            (0x2000, Key::BTN_TR),
            (0x4000, Key::BTN_THUMBL),
            (0x8000, Key::BTN_THUMBR),
        ] {
            data[..2].copy_from_slice(&mask.to_le_bytes());
            let events = report(profile, 0x20, &data).unwrap();
            let down: Vec<_> = events
                .iter()
                .filter(|e| e.event_type() == evdev::EventType::KEY && e.value() != 0)
                .map(|e| e.code())
                .collect();
            assert_eq!(down, [key.0]);
        }
        for (hat, x, y) in [
            (1, 0, -1),
            (2, 0, 1),
            (4, -1, 0),
            (8, 1, 0),
            (9, 1, -1),
            (0, 0, 0),
        ] {
            data[1] = hat;
            let events = report(profile, 0x20, &data).unwrap();
            assert!(events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_HAT0X, x)));
            assert!(events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_HAT0Y, y)));
        }
    }

    #[test]
    fn original_elite_paddles_preserve_mapped_input() {
        let profile = original_elite(29);
        let standard = original_elite(14);
        let mut data = [0; 29];
        data[..4].copy_from_slice(&[0x10, 0x20, 0x34, 0x01]);
        data[14..16].copy_from_slice(&[0x10, 0x20]);
        data[20] = 42; // Raw analog state differs.
        for (bits, expected) in [
            (2, [1, 0, 0, 0]),
            (8, [0, 1, 0, 0]),
            (1, [0, 0, 1, 0]),
            (4, [0, 0, 0, 1]),
            (0xff, [1; 4]),
            (0xf0, [0; 4]),
        ] {
            data[28] = bits;
            let events = report(profile, 0x20, &data).unwrap();
            for (key, value) in GRIPS.into_iter().zip(expected) {
                assert!(events.contains(&*KeyEvent::new(key, value)));
            }
            let base = report(standard, 0x20, &data[..14]).unwrap();
            assert_eq!(events.len(), base.len() + 4);
            assert!(base.iter().all(|e| events.contains(e)));
        }
        data[28] = 15;
        for raw in [14, 15] {
            data[raw] ^= 0x10;
            let events = report(profile, 0x20, &data).unwrap();
            assert!(events.contains(&*KeyEvent::new(Key::BTN_SOUTH, 1)));
            assert!(events.contains(&*KeyEvent::new(Key::BTN_TR, 1)));
            for key in GRIPS {
                assert!(events.contains(&*KeyEvent::new(key, 0)));
            }
            data[raw] ^= 0x10;
        }
        for len in 0..29 {
            assert!(
                report(profile, 0x20, &data[..len]).is_none(),
                "length {len}"
            );
        }
        assert!(report(profile, 0x20, &[0; 30]).is_none());
        assert!(report(profile, 0x0c, &[0; 17]).is_none());
    }

    #[test]
    fn elite_inline_paddles_do_not_alias_share_or_disrupt_standard_input() {
        let blob = crate::metadata::gamepad_example((4, 8), 50, true);
        let profile = crate::metadata::profile(&blob, (0x045e, 0x0b00), (4, 8)).unwrap();
        let mut data = [0; 50];
        data[0] = 0x10;
        data[14] = 1;
        for (slot, share) in [(0, 0), (0, 1), (1, 1), (4, 0)] {
            data[15] = slot;
            data[32] = share;
            let events = report(profile, 0x20, &data).unwrap();
            assert!(events.contains(&*KeyEvent::new(Key::BTN_SOUTH, 1)));
            assert!(events.contains(&*KeyEvent::new(Key::KEY_RECORD, share.into())));
            assert!(events.contains(&*KeyEvent::new(GRIPS[0], i32::from(slot == 0))));
        }
        assert!(report(profile, 0x20, &data[..49]).is_none());

        let blob = crate::metadata::gamepad_example((5, 10), 46, false);
        let profile = crate::metadata::profile(&blob, (0x045e, 0x0b00), (5, 10)).unwrap();
        let short = report(profile, 0x20, &data[..14]).unwrap();
        assert!(short.contains(&*KeyEvent::new(Key::BTN_SOUTH, 1)));
        assert!(
            short
                .iter()
                .all(|event| !GRIPS.contains(&Key(event.code())))
        );
    }

    #[test]
    fn share_extension_ignores_vendor_bytes_and_navigation_has_no_sticks() {
        let profile = Profile {
            layout: Layout::Navigation,
            share: true,
            overflow_share: true,
            dli: true,
            input_max: 42,
            overflow_max: 24,
            ..crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
        };
        let mut input = [0; 42];
        input[4] = 1; // custom data before the function map
        input[38] = 1; // DLI timestamp after the function map
        for (function, expected) in [(7, 0), (1, 1)] {
            input[17] = function;
            let events = report(profile, 0x20, &input).unwrap();
            assert!(events.contains(&*KeyEvent::new(Key::KEY_RECORD, expected)));
            assert!(
                events
                    .iter()
                    .all(|e| e.event_type() != evdev::EventType::ABSOLUTE
                        || [Axis::ABS_HAT0X.0, Axis::ABS_HAT0Y.0].contains(&e.code()))
            );
        }
        let mut overflow = [0; 24];
        overflow[7] = 1;
        assert_eq!(
            report(profile, 0x26, &overflow).unwrap(),
            [*KeyEvent::new(Key::KEY_RECORD, 1)]
        );
        assert!(report(profile, 0x20, &input[..27]).is_none());
        assert!(report(profile, 0x26, &overflow[..17]).is_none());
        assert!(report(profile, 0x20, &input[..41]).is_some());
        assert!(report(profile, 0x26, &overflow[..23]).is_some());
    }

    #[test]
    fn variable_vendor_data_never_becomes_share_or_timestamp_input() {
        for dli in [false, true] {
            let profile = Profile {
                share: true,
                overflow_share: true,
                dli,
                input_max: 44,
                overflow_max: 24,
                ..crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap()
            };
            for (command, base, timestamp, max) in [
                (0x20, 14, if dli { DLI_BYTES } else { 0 }, profile.input_max),
                (0x26, 0, 0, profile.overflow_max),
            ] {
                let min = base + SHARE_BYTES + timestamp;
                for len in 0..=max + 1 {
                    let mut data = vec![1; len];
                    if !(min..=max).contains(&len) {
                        assert!(report(profile, command, &data).is_none());
                        continue;
                    }
                    // Every byte outside the map looks like a Share press.
                    let end = len - timestamp;
                    let start = end - SHARE_BYTES;
                    data[start..end].fill(0);
                    for position in [None, Some(start), Some(end - 1)] {
                        if let Some(index) = position {
                            data[index] = 1;
                        }
                        let events = report(profile, command, &data).unwrap();
                        assert!(events.contains(&*KeyEvent::new(
                            Key::KEY_RECORD,
                            i32::from(position.is_some())
                        )));
                        data[start..end].fill(0);
                    }
                }
            }
        }
    }
    #[test]
    fn handoff_keeps_uploaded_rumble_but_discards_offline_playback() -> io::Result<()> {
        let (fd, game) = std::os::unix::net::UnixDatagram::pair()?;
        fd.set_nonblocking(true)?;
        let profile = crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let mut pad = Pad::with_test_fd(profile, fd.into());
        pad.effect = Some(Rumble {
            magnitudes: [u16::MAX, 32768],
            delay: 0,
            length: 100,
        });
        let ff = |code, value| InputEvent::new(evdev::EventType::FORCEFEEDBACK.0, code, value);
        let play = ff(0, 1);
        write_report(&game, &mut vec![ff(FFEffectCode::FF_GAIN.0, 32768), play])?;
        let active = pad.feedback(true)?.unwrap();
        assert_eq!(active[4..7], [50, 25, 10]);
        assert_eq!(pad.feedback(false)?, Some(stop_rumble()));
        let mut resumed = pad.parked().resume(pad.device_fd()?.try_clone()?)?;
        drop(pad);
        write_report(&game, &mut vec![play])?;
        assert!(resumed.feedback(false)?.is_none());
        assert!(resumed.feedback(true)?.is_none());
        write_report(&game, &mut vec![play])?;
        assert_eq!(resumed.feedback(true)?, Some(active));
        Ok(())
    }

    #[test]
    fn gain_updates_active_rumble_without_restarting_playback() -> io::Result<()> {
        let profile = crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let mut pad = Pad::recording(profile);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let ff = |code, value| InputEvent::new(evdev::EventType::FORCEFEEDBACK.0, code, value);
        let gain = |v| ff(FFEffectCode::FF_GAIN.0, v);
        let play = ff(0, 1);
        let effect = |delay, length| Rumble {
            magnitudes: [u16::MAX, 32768],
            delay,
            length,
        };
        pad.effect = Some(effect(0, 0));
        assert_eq!(
            pad.process_feedback(true, [play], start)?.unwrap()[4..6],
            [100, 50]
        );
        assert_eq!(
            pad.process_feedback(true, [gain(32768)], at(100))?.unwrap()[4..6],
            [50, 25]
        );
        assert_eq!(
            pad.process_feedback(true, [gain(0)], at(200))?,
            Some(stop_rumble())
        );
        assert!(pad.process_feedback(true, [], at(2800))?.is_none());
        assert_eq!(
            pad.process_feedback(true, [gain(65535)], at(3000))?
                .unwrap()[4..6],
            [100, 50]
        );
        assert_eq!(
            pad.process_feedback(true, [ff(0, 0)], at(3010))?,
            Some(stop_rumble())
        );
        assert!(
            pad.process_feedback(true, [gain(32768)], at(3020))?
                .is_none()
        );

        pad.process_feedback(true, [play], at(3100))?;
        assert_eq!(
            pad.process_feedback(false, [], at(3200))?,
            Some(stop_rumble())
        );
        assert!(
            pad.process_feedback(true, [gain(65535)], at(3300))?
                .is_none()
        );

        pad.effect = Some(effect(100, 200));
        assert_eq!(
            pad.process_feedback(true, [gain(32768), ff(0, 2)], at(4000))?,
            Some(stop_rumble())
        );
        assert_eq!(
            pad.process_feedback(true, [gain(65535)], at(4050))?,
            Some(stop_rumble())
        );
        assert_eq!(
            pad.process_feedback(true, [], at(4100))?.unwrap()[4..],
            [100, 50, 20, 0, 0]
        );
        assert_eq!(
            pad.process_feedback(true, [gain(32768)], at(4200))?
                .unwrap()[4..],
            [50, 25, 10, 0, 0]
        );
        assert_eq!(
            pad.process_feedback(true, [], at(4300))?,
            Some(stop_rumble())
        );
        assert_eq!(
            pad.process_feedback(true, [], at(4400))?.unwrap()[4..],
            [50, 25, 20, 0, 0]
        );
        assert_eq!(
            pad.process_feedback(true, [], at(4600))?,
            Some(stop_rumble())
        );
        assert!(
            pad.process_feedback(true, [gain(65535)], at(4700))?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn gamepad_stops_even_if_the_final_packet_is_lost() -> io::Result<()> {
        let profile = crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let mut pad = Pad::recording(profile);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let play = |count| InputEvent::new(evdev::EventType::FORCEFEEDBACK.0, 0, count);
        for (length, count) in [(0, 1), (2550, 1), (100, 100), (u16::MAX, i32::MAX)] {
            pad.effect = Some(Rumble {
                magnitudes: [u16::MAX, 0],
                delay: 0,
                length,
            });
            let first = pad.process_feedback(true, [play(count)], start)?.unwrap();
            assert_eq!(first[4..], [100, 0, 20, 0, 0]);
            assert!(pad.process_feedback(true, [], at(99))?.is_none());
            assert_eq!(pad.process_feedback(true, [], at(100))?, Some(first));
            // Ignore the stop on the wire. The last pulse expires at 300ms.
            assert_eq!(
                pad.process_feedback(true, [play(0)], at(110))?,
                Some(stop_rumble())
            );
            for ms in [200, 300, 2500] {
                assert!(pad.process_feedback(true, [], at(ms))?.is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn replacing_a_playing_effect_updates_the_motors_without_restarting() -> io::Result<()> {
        let profile = crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap();
        let mut pad = Pad::recording(profile);
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let play = InputEvent::new(evdev::EventType::FORCEFEEDBACK.0, 0, 1);
        pad.effect = Some(Rumble {
            magnitudes: [u16::MAX, 0],
            delay: 0,
            length: 500,
        });
        pad.process_feedback(true, [play], start)?;
        pad.effect.as_mut().unwrap().magnitudes = [0; 2];
        pad.update_playback(at(40));
        assert_eq!(pad.process_feedback(true, [], at(40))?, Some(stop_rumble()));
        assert!(pad.process_feedback(true, [], at(100))?.is_none());
        pad.effect.as_mut().unwrap().magnitudes = [0, u16::MAX];
        pad.update_playback(at(420));
        assert_eq!(
            pad.process_feedback(true, [], at(420))?.unwrap()[4..],
            [0, 100, 8, 0, 0]
        );
        assert_eq!(
            pad.process_feedback(true, [], at(500))?,
            Some(stop_rumble())
        );
        Ok(())
    }

    #[test]
    fn class_vibration_stops_and_repeats_on_schedule() {
        let start = Instant::now();
        let delay = Duration::from_millis(10);
        let duration = Duration::from_millis(100);
        let on = [0, 15, 0, 0, 100, 50, 0, 0, 0];
        let mut cycle = MotorCycle {
            magnitudes: [u16::MAX, 32768],
            start,
            replay: FFReplay {
                delay: 10,
                length: 100,
            },
            count: 2,
            gamepad: false,
            next_write: Some(start),
        };
        assert_eq!(cycle.next(start, u16::MAX), Some(stop_rumble()));
        assert_eq!(cycle.next(start + delay, u16::MAX), Some(on));
        assert_eq!(
            cycle.next(start + delay + duration, u16::MAX),
            Some(stop_rumble())
        );
        assert_eq!(cycle.next(start + delay * 2 + duration, u16::MAX), Some(on));
        assert_eq!(
            cycle.next(start + delay * 2 + duration * 2, u16::MAX),
            Some(stop_rumble())
        );
        assert!(
            cycle
                .next(start + Duration::from_secs(1), u16::MAX)
                .is_none()
        );
    }
    #[test]
    fn gamepad_rumble_preserves_native_timing_and_schedules_overflow() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let cycle = |length, delay, count| MotorCycle {
            magnitudes: [u16::MAX, 32768],
            replay: FFReplay { length, delay },
            count,
            start,
            gamepad: true,
            next_write: Some(start),
        };
        let mut native = cycle(80, 20, 2);
        assert_eq!(native.next(start, u16::MAX).unwrap()[6..], [8, 2, 1]);
        assert!(native.next(at(100), u16::MAX).is_none());
        let mut repeated = cycle(2550, 2550, 256);
        assert_eq!(repeated.next(start, u16::MAX), Some(stop_rumble()));
        assert_eq!(repeated.next(at(2550), u16::MAX).unwrap()[6..], [20, 0, 0]);

        let mut long = cycle(4000, 3000, 2);
        assert_eq!(long.next(start, u16::MAX), Some(stop_rumble()));
        assert!(long.next(at(2999), u16::MAX).is_none());
        assert_eq!(long.next(at(3000), u16::MAX).unwrap()[6..], [20, 0, 0]);
        assert_eq!(long.next(at(5500), u16::MAX).unwrap()[6..], [20, 0, 0]);
        assert_eq!(long.next(at(7000), u16::MAX), Some(stop_rumble()));
        // Resume in the middle of the second pulse, then expire on schedule.
        assert_eq!(long.next(at(13000), u16::MAX).unwrap()[6..], [20, 0, 0]);
        assert_eq!(long.next(at(14000), u16::MAX), Some(stop_rumble()));
        assert!(long.next(at(15000), u16::MAX).is_none());

        let mut repeats = cycle(100, 0, 257);
        assert_eq!(repeats.next(at(25600), u16::MAX).unwrap()[6..], [10, 0, 0]);
        assert_eq!(repeats.next(at(25700), u16::MAX), Some(stop_rumble()));
        let mut indefinite = cycle(0, 0, 1);
        for ms in [0, 2500, 9000] {
            assert_eq!(indefinite.next(at(ms), u16::MAX).unwrap()[6..], [20, 0, 0]);
        }
    }

    #[test]
    fn gamepad_rumble_does_not_round_each_repeat_up() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut continuous = MotorCycle {
            magnitudes: [u16::MAX, 0],
            replay: FFReplay {
                length: 11,
                delay: 0,
            },
            count: 100,
            start,
            gamepad: true,
            next_write: Some(start),
        };
        // Back-to-back pulses are one continuous 1.1 s effect.
        assert_eq!(continuous.next(start, u16::MAX).unwrap()[6..], [20, 0, 0]);
        assert!(continuous.next(at(11), u16::MAX).is_none());
        assert_eq!(
            continuous.next(at(1000), u16::MAX).unwrap()[6..],
            [10, 0, 0]
        );
        assert!(continuous.expired(at(1100)));

        // Non-representable delays and lengths follow the original timeline,
        // even when a poll missed part of a pulse.
        let mut pulsed = MotorCycle {
            replay: FFReplay {
                length: 21,
                delay: 13,
            },
            count: 3,
            next_write: Some(start),
            ..continuous
        };
        assert_eq!(pulsed.next(start, u16::MAX), Some(stop_rumble()));
        assert!(pulsed.next(at(12), u16::MAX).is_none());
        assert_eq!(pulsed.next(at(13), u16::MAX).unwrap()[6..], [3, 0, 0]);
        assert_eq!(pulsed.next(at(34), u16::MAX), Some(stop_rumble()));
        let late = at(50) + Duration::from_micros(900);
        assert_eq!(pulsed.next(late, u16::MAX).unwrap()[6..], [2, 0, 0]);
        assert_eq!(pulsed.next(at(68), u16::MAX), Some(stop_rumble()));
        assert_eq!(pulsed.next(at(81), u16::MAX).unwrap()[6..], [3, 0, 0]);
        assert_eq!(pulsed.next(at(102), u16::MAX), Some(stop_rumble()));
        assert!(pulsed.next(at(112), u16::MAX).is_none());
    }

    #[test]
    fn delayed_rumble_shorter_than_the_write_interval_still_plays() {
        let start = Instant::now();
        let mut cycle = MotorCycle {
            magnitudes: [u16::MAX, 0],
            replay: FFReplay {
                length: 4,
                delay: 6,
            },
            count: 1,
            start,
            gamepad: true,
            next_write: Some(start),
        };
        // Sending a stop first would suppress the entire effect until expiry.
        assert_eq!(cycle.next(start, u16::MAX).unwrap()[4..], [100, 0, 1, 0, 0]);
        assert!(cycle.expired(start + Duration::from_millis(10)));
    }

    #[test]
    fn stick_trigger_and_hat_ranges() {
        let mut d = [0; 14];
        d[1] = 0x09;
        d[2..4].copy_from_slice(&1023u16.to_le_bytes());
        d[8..10].copy_from_slice(&i16::MAX.to_le_bytes());
        let events = report(
            crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap(),
            0x20,
            &d,
        )
        .unwrap();
        for (axis, val) in [
            (Axis::ABS_Y, -32768),
            (Axis::ABS_Z, 1023),
            (Axis::ABS_HAT0X, 1),
            (Axis::ABS_HAT0Y, -1),
        ] {
            assert!(
                events
                    .iter()
                    .any(|e| e.event_type() == evdev::EventType::ABSOLUTE
                        && e.code() == axis.0
                        && e.value() == val)
            )
        }
        assert!(
            report(
                crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap(),
                0x20,
                &d[..13]
            )
            .is_none()
        )
    }
    pub(crate) fn reader(pad: &mut Pad) -> io::Result<Device> {
        let path = pad.event_path.as_ref().expect("expected a uinput pad");
        for _ in 0..50 {
            match Device::open(path) {
                Ok(dev) => {
                    dev.set_nonblocking(true)?;
                    return Ok(dev);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) => {}
                Err(e) => return Err(e),
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Err(io::Error::other(
            "could not open virtual gamepad event node",
        ))
    }
    #[test]
    #[ignore = "requires writable /dev/uinput and access to the resulting event devices"]
    fn linux_two_gamepads() -> io::Result<()> {
        let mut a = Pad::create(
            1,
            "Xbox One Wireless Controller",
            None,
            (0x045e, 0x02dd),
            0x100,
            crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap(),
            None,
        )?;
        let mut b = Pad::create(
            2,
            "Xbox Elite Wireless Controller",
            None,
            (0x045e, 0x02e3),
            0x100,
            original_elite(29),
            None,
        )?;
        let (mut da, mut db) = (reader(&mut a)?, reader(&mut b)?);
        assert_eq!(da.name(), Some("[1] Xbox One Wireless Controller"));
        assert_eq!(db.name(), Some("[2] Xbox Elite Wireless Controller"));
        let mut data = [0; 14];
        data[0] = 0x10;
        data[6..8].copy_from_slice(&16000i16.to_le_bytes());
        a.input(0x20, &data)?;
        assert_eq!(db.input_id().product(), 0x02e3);
        assert!(db.supported_ff().unwrap().contains(FFEffectCode::FF_RUMBLE));
        assert!(!db.supported_keys().unwrap().contains(Key::KEY_RECORD));
        assert!(!db.supported_absolute_axes().unwrap().contains(ABS_PROFILE));
        let mut elite = [0; 29];
        elite[0] = 0x20;
        elite[14] = 0x20;
        elite[28] = 15;
        b.input(0x20, &elite)?;
        let first = da.fetch_events()?.collect::<Vec<_>>();
        let second = db.fetch_events()?.collect::<Vec<_>>();
        for events in [&first, &second] {
            let (end, controls) = events.split_last().unwrap();
            assert!(matches!(
                end.destructure(),
                EventSummary::Synchronization(_, SynchronizationCode::SYN_REPORT, _)
            ));
            assert!(
                controls
                    .iter()
                    .all(|e| e.event_type() != evdev::EventType::SYNCHRONIZATION)
            );
        }
        let pressed = |ev: &[InputEvent], key: Key| {
            ev.iter().any(|e| {
                e.event_type() == evdev::EventType::KEY && e.code() == key.0 && e.value() == 1
            })
        };
        assert!(pressed(&first, Key::BTN_SOUTH) && !pressed(&first, Key::BTN_EAST));
        assert!(pressed(&second, Key::BTN_EAST) && !pressed(&second, Key::BTN_SOUTH));
        for key in GRIPS {
            assert!(pressed(&second, key) && !pressed(&first, key));
        }
        a.neutralize()?;
        assert!(!da.get_key_state()?.contains(Key::BTN_SOUTH));
        assert_eq!(da.get_abs_state()?[Axis::ABS_X.0 as usize].value, 0);
        assert!(db.get_key_state()?.contains(Key::BTN_EAST));
        // The consumer and driver must run concurrently for upload to complete.
        let (observed, observed_rx) = std::sync::mpsc::channel();
        let feedback_worker = std::thread::spawn(move || -> io::Result<()> {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut played = false;
            while std::time::Instant::now() < end {
                if let Some(packet) = a.feedback(true)? {
                    if packet[4] == 100 && packet[5] == 0 && packet[6] == 10 {
                        played = true;
                        let _ = observed.send(());
                    } else if played && packet == stop_rumble() {
                        return Ok(());
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            Err(io::Error::other("timed out waiting for virtual rumble"))
        });
        let mut effect = da.upload_ff_effect(FFEffectData {
            direction: 0,
            trigger: Default::default(),
            replay: evdev::FFReplay {
                length: 100,
                delay: 0,
            },
            kind: FFEffectKind::Rumble {
                strong_magnitude: 65535,
                weak_magnitude: 0,
            },
        })?;
        effect.play(1)?;
        observed_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(io::Error::other)?;
        assert!(b.feedback(true)?.is_none());
        effect.stop()?;
        feedback_worker.join().unwrap()?;
        drop(effect);
        b.auxiliary(AuxiliaryInput::Guide(true))?;
        assert!(pressed(
            &db.fetch_events()?.collect::<Vec<_>>(),
            Key::BTN_MODE
        ));
        b.neutralize()?;
        let keys = db.get_key_state()?;
        assert!(!keys.contains(Key::BTN_MODE));
        assert!(GRIPS.iter().all(|key| !keys.contains(*key)));
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux uinput and evdev force-feedback ioctls"]
    fn linux_wheel_force_feedback() -> io::Result<()> {
        use crate::metadata::{class_example, profile};
        use evdev::{FFEnvelope, FFReplay};
        let raw = class_example(
            "Microsoft.Xbox.Input.Wheel",
            &[],
            &[],
            &[
                (32, 17, 16),
                (33, 11, 16),
                (10, 3, 8),
                (11, 60, 8),
                (12, 9, 8),
                (13, 53, 8),
            ],
        );
        let profile = profile(&raw, (0, 0), (1, 0)).unwrap();
        let controls = Controls::parse(Layout::Wheel, &[10, 8, 8, 0, 0, 0, 0, 0, 0, 1, 0]).unwrap();
        let mut pad = Pad::create(
            1,
            "Test wheel",
            None,
            (0xfade, 0x9981),
            1,
            profile,
            Some(controls),
        )?;
        let mut device = reader(&mut pad)?;
        let ff = device.supported_ff().unwrap();
        assert!(ff.contains(FFEffectCode::FF_CONSTANT) && ff.contains(FFEffectCode::FF_PERIODIC));
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || -> io::Result<()> {
            let end = Instant::now() + Duration::from_secs(4);
            let mut played = false;
            while Instant::now() < end {
                pad.feedback(true)?;
                for (cmd, bytes) in pad.wheel.as_mut().unwrap().tick(Instant::now(), true) {
                    if cmd == 11 && bytes[2..6] == 1f32.to_le_bytes() && !played {
                        tx.send(()).unwrap();
                        played = true
                    }
                    if cmd == 12 && bytes[0] == 0x2f && played {
                        return Ok(());
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(io::Error::other("wheel play/stop did not reach GIP"))
        });
        let rumble = device.upload_ff_effect(FFEffectData {
            direction: 0,
            trigger: Default::default(),
            replay: Default::default(),
            kind: FFEffectKind::Rumble {
                strong_magnitude: 100,
                weak_magnitude: 80,
            },
        });
        assert_eq!(
            rumble.err().and_then(|e| e.raw_os_error()),
            Some(nix::libc::EOPNOTSUPP)
        );
        let mut effect = device.upload_ff_effect(FFEffectData {
            direction: 0xc000,
            trigger: Default::default(),
            replay: FFReplay {
                delay: 0,
                length: 0,
            },
            kind: FFEffectKind::Constant {
                level: 32767,
                envelope: FFEnvelope {
                    attack_length: 0,
                    attack_level: 0,
                    fade_length: 0,
                    fade_level: 0,
                },
            },
        })?;
        effect.play(1)?;
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        effect.stop()?;
        worker.join().unwrap()
    }
}
