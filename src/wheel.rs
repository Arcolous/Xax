// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! H001861 class messages and H001443 equation VM (opcode and operand tables).
use evdev::{FFCondition, FFEffectData, FFEffectKind, FFEnvelope, FFWaveform};
use std::{
    f32::consts::TAU,
    time::{Duration, Instant},
};

pub type Packet = (u8, Vec<u8>);
pub const SLOTS: usize = 16;
const PERIOD: Duration = Duration::from_millis(10);

fn equation(axis: u8) -> Packet {
    // On the first pass save Lt (100 us ticks) in E0. Stop after 500 ticks
    // unless the host renews the effect with START, which clears E0..E3.
    let code = [
        0x03, 0x41, 0x10, 2, // SKPN E1,2
        0xa0, 0x2b, 0x40, // MOV Lt,E0
        0xa0, 1, 0x41, // MOV 1,E1
        0xd2, 0x2b, 0x40, 0x42, // DIFF_FL Lt,E0,E2
        0x41, 0x42, 0x13, 0x43, 0xfa, 0, 0, 0x42, // GTE E2,500.0,E2
        0x09, 0x42, // STPN E2
        0xa0, 0x10, axis, 0x50, // MOV axis,As
        0xa0, 0x14, axis, 0x53, // MOV (axis),Af+
        0x04,
    ];
    let mut bytes = vec![0; 53];
    bytes[0] = axis;
    bytes[1..3].copy_from_slice(&(code.len() as u16).to_le_bytes());
    bytes[5..5 + code.len()].copy_from_slice(&code);
    (13, bytes)
}
fn memory(values: &[(u8, f32)]) -> Packet {
    let mut bytes = vec![0; 60];
    for chunk in bytes.as_chunks_mut::<6>().0 {
        chunk[..2].fill(255)
    }
    for (&(axis, value), chunk) in values.iter().zip(bytes.as_chunks_mut::<6>().0) {
        chunk[..2].copy_from_slice(&u16::from(axis).to_le_bytes());
        chunk[2..].copy_from_slice(&value.clamp(-1.0, 1.0).to_le_bytes());
    }
    (11, bytes)
}
fn states(changes: &[(u8, u8)]) -> Packet {
    let mut bytes = vec![255; 9];
    bytes[8] = 0;
    for &(axis, state) in changes {
        let slot = &mut bytes[usize::from(axis) / 2];
        let shift = if axis.is_multiple_of(2) { 4 } else { 0 };
        *slot = (*slot & !(15 << shift)) | (state << shift);
    }
    (12, bytes)
}
#[derive(Clone, Copy)]
struct Effect {
    data: FFEffectData,
    derivative: Option<FFCondition>,
    play: Option<(Instant, u32)>,
}
impl Effect {
    fn elapsed(&mut self, now: Instant) -> Option<f32> {
        let (start, count) = self.play?;
        let elapsed = now.saturating_duration_since(start).as_millis();
        let delay = u128::from(self.data.replay.delay);
        let length = u128::from(self.data.replay.length);
        let phase = if length == 0 {
            elapsed
        } else {
            let cycle = delay + length;
            if elapsed / cycle >= u128::from(count) {
                self.play = None;
                return None;
            }
            elapsed % cycle
        };
        Some(phase.checked_sub(delay)? as f32)
    }
}
fn level(n: i16) -> f32 {
    (f32::from(n) / 32767.).max(-1.)
}
fn envelope(magnitude: f32, e: FFEnvelope, t: f32, length: f32) -> f32 {
    let edge = |v: u16| ((f32::from(v) / 32767.).min(1.)).copysign(magnitude);
    if t < f32::from(e.attack_length) {
        let a = edge(e.attack_level);
        a + (magnitude - a) * t / f32::from(e.attack_length)
    } else if e.fade_length != 0 && length > 0. && length - t < f32::from(e.fade_length) {
        let f = edge(e.fade_level);
        f + (magnitude - f) * (length - t) / f32::from(e.fade_length)
    } else {
        magnitude
    }
}
#[derive(Clone, Copy, Default)]
struct Motion {
    position: f32,
    velocity: f32,
    acceleration: f32,
}
fn restoring(c: FFCondition, reading: f32, friction: bool) -> f32 {
    let delta = reading - level(c.center);
    let distance = delta.abs() - f32::from(c.deadband) / 65535.;
    if distance <= 0. {
        return 0.;
    }
    let (k, sat) = if delta > 0. {
        (c.right_coefficient, c.right_saturation)
    } else {
        (c.left_coefficient, c.left_saturation)
    };
    let response = if friction { 1. } else { distance };
    let limit = f32::from(sat) / 65535.;
    (-delta.signum() * level(k) * response).clamp(-limit, limit)
}
fn force(data: FFEffectData, t: f32, motion: Motion, derivative: Option<FFCondition>) -> f32 {
    use FFEffectKind::*;
    let len = f32::from(data.replay.length);
    let env = |amp, e| envelope(amp, e, t, len);
    let value = match data.kind {
        Constant {
            level: n,
            envelope: e,
        } => env(level(n), e),
        Ramp {
            start_level,
            end_level,
            envelope: e,
        } => env(
            level(start_level) + (level(end_level) - level(start_level)) * t / len,
            e,
        ),
        Periodic {
            waveform,
            period,
            magnitude,
            offset,
            phase,
            envelope: e,
        } => {
            let p = (t / f32::from(period) + f32::from(phase) / 65536.).fract();
            let wave = match waveform {
                FFWaveform::Sine => (p * TAU).sin(),
                FFWaveform::Square => {
                    if p < 0.5 {
                        1.
                    } else {
                        -1.
                    }
                }
                FFWaveform::Triangle => 1. - 4. * ((p + 0.25).fract() - 0.5).abs(),
                FFWaveform::SawUp => 2. * p - 1.,
                FFWaveform::SawDown => 1. - 2. * p,
            };
            level(offset) + wave * env(level(magnitude), e)
        }
        Spring { condition } => return restoring(condition[0], motion.position, false),
        Friction { condition } => return restoring(condition[0], motion.velocity, true),
        Damper => return derivative.map_or(0., |c| restoring(c, motion.velocity, false)),
        Inertia => return derivative.map_or(0., |c| restoring(c, motion.acceleration, false)),
        _ => return 0.,
    };
    -value * (f32::from(data.direction) * TAU / 65536.).sin()
}

pub struct Wheel {
    pub mask: u8,
    motors: u8,
    slots: [Option<Effect>; SLOTS],
    direct: [Option<(f32, Instant)>; 7],
    installed: u8,
    active: u8,
    gain: f32,
    next: Instant,
    motion: Motion,
    moved: Option<Instant>,
    last_rumble: [u8; 2],
}
impl Wheel {
    pub fn new(mask: u8, motors: u8, now: Instant) -> Self {
        Self {
            mask: mask & 127,
            motors,
            slots: [None; SLOTS],
            direct: [None; 7],
            installed: 0,
            active: 0,
            gain: 1.,
            next: now,
            motion: Motion::default(),
            moved: None,
            last_rumble: [0; 2],
        }
    }
    pub fn position(&mut self, x: f32, now: Instant) {
        if let Some(last) = self.moved {
            let dt = now.saturating_duration_since(last).as_secs_f32();
            if dt > 0. {
                let v = (x - self.motion.position) / dt;
                self.motion.acceleration = (v - self.motion.velocity) / dt;
                self.motion.velocity = v
            }
        }
        self.motion.position = x;
        self.moved = Some(now);
    }
    pub fn upload_slot(
        &self,
        id: i16,
        data: FFEffectData,
        derivative: Option<FFCondition>,
    ) -> Result<usize, i32> {
        use FFEffectKind::*;
        let supported = match data.kind {
            Rumble { .. } => self.motors != 0,
            Damper | Inertia => self.mask & 1 != 0 && derivative.is_some(),
            Periodic { period, .. } => self.mask & 1 != 0 && period > 0,
            Ramp { .. } => self.mask & 1 != 0 && data.replay.length != 0,
            Constant { .. } | Spring { .. } | Friction { .. } => self.mask & 1 != 0,
        };
        if !supported || data.trigger.button != 0 {
            return Err(nix::libc::EOPNOTSUPP);
        }
        let id = if id == -1 {
            self.slots
                .iter()
                .position(Option::is_none)
                .ok_or(nix::libc::ENOSPC)?
        } else {
            usize::try_from(id).map_err(|_| nix::libc::EINVAL)?
        };
        if id >= self.slots.len() {
            return Err(nix::libc::EINVAL);
        }
        Ok(id)
    }

    pub fn store(&mut self, id: usize, data: FFEffectData, derivative: Option<FFCondition>) {
        let slot = &mut self.slots[id];
        *slot = Some(Effect {
            data,
            derivative,
            play: slot.and_then(|s| s.play),
        });
    }
    pub fn erase(&mut self, id: u32) {
        if let Some(s) = self.slots.get_mut(id as usize) {
            *s = None;
            self.next = Instant::now()
        }
    }
    pub fn gain(&mut self, v: i32) {
        self.gain = v.clamp(0, 65535) as f32 / 65535.;
    }
    pub fn play(&mut self, id: u16, count: i32, now: Instant) {
        if let Some(Some(s)) = self.slots.get_mut(usize::from(id)) {
            s.play = (count > 0).then_some((now, count as u32));
            self.next = now
        }
    }
    pub fn direct(
        &mut self,
        axis: u8,
        value: i16,
        ms: u16,
        now: Instant,
    ) -> Result<(), &'static str> {
        if axis >= 7 || self.mask & (1 << axis) == 0 {
            return Err("unsupported force axis");
        }
        if !(-1000..=1000).contains(&value) {
            return Err("force must be between -1000 and 1000");
        }
        self.direct[usize::from(axis)] = (ms != 0 && value != 0).then_some((
            f32::from(value) / 1000.,
            now + Duration::from_millis(u64::from(ms)),
        ));
        self.next = now;
        Ok(())
    }
    pub fn tick(&mut self, now: Instant, rumble_enabled: bool) -> Vec<Packet> {
        // Drop delayed and repeated playback even between force updates.
        if !rumble_enabled {
            for effect in self.slots.iter_mut().flatten() {
                if matches!(effect.data.kind, FFEffectKind::Rumble { .. }) {
                    effect.play = None;
                }
            }
        }
        if now < self.next && (rumble_enabled || self.last_rumble == [0; 2]) {
            return vec![];
        }
        self.next = now + PERIOD;
        let mut axes = [0.; 7];
        let mut motors = [0f32; 2];
        let mut motion = self.motion;
        if self
            .moved
            .is_none_or(|t| now.saturating_duration_since(t) >= PERIOD * 3)
        {
            motion.velocity = 0.;
            motion.acceleration = 0.;
        }
        for effect in self.slots.iter_mut().flatten() {
            if let Some(t) = effect.elapsed(now) {
                match effect.data.kind {
                    FFEffectKind::Rumble {
                        strong_magnitude,
                        weak_magnitude,
                    } => {
                        motors[0] += f32::from(strong_magnitude) / 65535.;
                        motors[1] += f32::from(weak_magnitude) / 65535.;
                    }
                    _ => axes[0] += force(effect.data, t, motion, effect.derivative),
                }
            }
        }
        let mut commands = vec![];
        let mut active = 0;
        let mut values = vec![];
        let mut changes = vec![];
        for (axis, &v) in axes.iter().enumerate() {
            let direct = self.direct[axis]
                .filter(|(_, end)| now < *end)
                .map_or(0., |(v, _)| v);
            let torque = (direct + v * self.gain).clamp(-1., 1.);
            let bit = 1 << axis;
            let axis = axis as u8;
            if torque != 0. && self.mask & bit != 0 {
                if self.installed & bit == 0 {
                    commands.push(equation(axis));
                    self.installed |= bit
                }
                values.push((axis, torque));
                changes.push((axis, 1));
                active |= bit;
            } else if self.active & bit != 0 {
                changes.push((axis, 2))
            }
        }
        self.active = active;
        if !values.is_empty() {
            commands.push(memory(&values))
        }
        if !changes.is_empty() {
            commands.push(states(&changes))
        }
        let mut rumble = motors.map(|v| (v * self.gain * 255.).clamp(0., 255.).round() as u8);
        if self.motors == 1 {
            rumble = [rumble[0].max(rumble[1]), 0]
        }
        if rumble != self.last_rumble {
            commands.push((10, vec![3, rumble[0], rumble[1]]));
            self.last_rumble = rumble
        }
        commands
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use evdev::{FFCondition, FFReplay};
    fn effect(kind: FFEffectKind) -> FFEffectData {
        FFEffectData {
            direction: 0xc000,
            trigger: Default::default(),
            replay: FFReplay {
                delay: 0,
                length: 100,
            },
            kind,
        }
    }
    fn env() -> FFEnvelope {
        FFEnvelope {
            attack_length: 0,
            attack_level: 0,
            fade_length: 0,
            fade_level: 0,
        }
    }
    #[test]
    fn muting_cancels_only_vibration_and_requires_fresh_playback() {
        let now = Instant::now();
        let mut wheel = Wheel::new(1, 2, now);
        let rumble = effect(FFEffectKind::Rumble {
            strong_magnitude: u16::MAX,
            weak_magnitude: 0,
        });
        let slot = wheel.upload_slot(-1, rumble, None).unwrap();
        wheel.store(slot, rumble, None);
        let id = slot as u16;
        wheel.play(id, 1, now);
        assert_eq!(wheel.tick(now, true), [(10, vec![3, 255, 0])]);
        let t = now + PERIOD;
        wheel.direct(0, 500, 100, t).unwrap();
        let packets = wheel.tick(t, false);
        assert!(packets.iter().any(|p| p.0 == 11));
        assert_eq!(packets.last(), Some(&(10, vec![3, 0, 0])));
        wheel.play(id, 1, t + Duration::from_millis(1));
        assert!(wheel.tick(t, false).iter().all(|p| p.0 != 10));
        assert!(wheel.tick(t + PERIOD, true).iter().all(|p| p.0 != 10));
        wheel.play(id, 1, t + PERIOD);
        assert_eq!(
            wheel.tick(t + PERIOD, true).last(),
            Some(&(10, vec![3, 255, 0]))
        );
    }

    #[test]
    fn effect_slots_gain_replay_and_axis_packets() {
        let now = Instant::now();
        let mut wheel = Wheel::new(5, 0, now);
        let mut data = effect(FFEffectKind::Constant {
            level: 32767,
            envelope: env(),
        });
        data.replay = FFReplay {
            delay: 20,
            length: 30,
        };
        let id = wheel.upload_slot(-1, data, None).unwrap();
        wheel.store(id, data, None);
        wheel.gain(32768);
        wheel.play(id as u16, 2, now);
        assert!(wheel.tick(now, true).is_empty());
        let t = |ms| now + Duration::from_millis(ms);
        let packets = wheel.tick(t(20), true);
        assert_eq!(
            packets.iter().map(|p| p.0).collect::<Vec<_>>(),
            [13, 11, 12]
        );
        assert_eq!(&packets[0].1[..5], &[0, 33, 0, 0, 0]);
        assert_eq!(&packets[1].1[..2], &[0, 0]);
        assert!((f32::from_le_bytes(packets[1].1[2..6].try_into().unwrap()) - 0.5).abs() < 0.0001);
        assert!(
            packets[1].1[6..]
                .as_chunks::<6>()
                .0
                .iter()
                .all(|x| *x == [255, 255, 0, 0, 0, 0])
        );
        assert_eq!(packets[2], states(&[(0, 1)]));
        assert_eq!(wheel.tick(t(50), true), [states(&[(0, 2)])]);
        assert_eq!(wheel.tick(t(70), true).last(), Some(&states(&[(0, 1)])));
        assert!(wheel.direct(1, 1000, 10, t(80)).is_err());
        wheel.direct(2, -1000, 5, t(80)).unwrap();
        let p = wheel.tick(t(80), true);
        assert_eq!(p[0], equation(2));
        assert_eq!(p.last(), Some(&states(&[(0, 1), (2, 1)])));
        assert_eq!(wheel.tick(t(100), true), [states(&[(0, 2), (2, 2)])]);
        wheel.erase(id as u32);
        assert!(wheel.tick(t(120), true).is_empty());
    }

    // Interpret the subset of H001443 used on-device so offsets, operand
    // widths, and the loss-of-host watchdog are checked together.
    fn vm_pass(
        code: &[u8],
        regs: &mut [u32; 4],
        ticks: u32,
        memory: &[f32; 7],
    ) -> Option<(usize, f32)> {
        let mut ip = 0;
        let mut skip = 0;
        let mut axis = 0;
        let mut output = 0.;
        while ip < code.len() {
            let op = code[ip];
            ip += 1;
            let operands = match op {
                0x04 => 0,
                0x09 => 1,
                0x03 | 0xa0 => 2,
                0xd2 | 0x41 => 3,
                _ => panic!("unknown wheel opcode"),
            };
            let mut values = [0u32; 3];
            let mut dest = 0;
            for v in &mut values[..operands] {
                dest = code[ip];
                ip += 1;
                *v = match dest {
                    0 | 1 => u32::from(dest),
                    0x10 => {
                        ip += 1;
                        u32::from(code[ip - 1])
                    }
                    0x13 => {
                        ip += 4;
                        u32::from_be_bytes(code[ip - 4..ip].try_into().unwrap())
                    }
                    0x14 => {
                        ip += 1;
                        memory[usize::from(code[ip - 1])].to_bits()
                    }
                    0x2b => ticks,
                    0x40..=0x43 => regs[usize::from(dest - 0x40)],
                    0x50 | 0x53 => 0,
                    _ => panic!("unknown wheel operand"),
                };
            }
            if skip != 0 {
                skip -= 1;
                continue;
            }
            let [a, b, _] = values;
            match op {
                0x03 => {
                    if a != 0 {
                        skip = b
                    }
                }
                0x04 => break,
                0x09 => {
                    if a != 0 {
                        return None;
                    }
                }
                _ => {
                    let v = match op {
                        0xa0 => a,
                        0xd2 => (a.wrapping_sub(b) as f32).to_bits(),
                        0x41 => {
                            if f32::from_bits(a) >= f32::from_bits(b) {
                                1f32.to_bits()
                            } else {
                                0
                            }
                        }
                        _ => unreachable!(),
                    };
                    match dest {
                        0x40..=0x43 => regs[usize::from(dest - 0x40)] = v,
                        0x50 => axis = v as usize,
                        0x53 => output += f32::from_bits(v),
                        _ => panic!("invalid destination"),
                    }
                }
            }
        }
        Some((axis, output))
    }
    #[test]
    fn wheel_equation_expires_without_refresh_across_clock_wrap() {
        let (_, packet) = equation(3);
        let len = usize::from(u16::from_le_bytes([packet[1], packet[2]]));
        let code = &packet[5..5 + len];
        let mut regs = [0; 4];
        let memory = [0., 0., 0., -0.25, 0., 0., 0.];
        let start = u32::MAX - 200;
        for elapsed in [0, 1, 499] {
            assert_eq!(
                vm_pass(code, &mut regs, start.wrapping_add(elapsed), &memory),
                Some((3, -0.25))
            );
        }
        assert_eq!(
            vm_pass(code, &mut regs, start.wrapping_add(500), &memory),
            None
        );
        assert_eq!(vm_pass(code, &mut [0; 4], 3000, &memory), Some((3, -0.25)));
    }
    #[test]
    fn force_shapes_include_envelope_direction_and_feedback() {
        let shape = |kind, t, x, v| {
            force(
                effect(kind),
                t,
                Motion {
                    position: x,
                    velocity: v,
                    acceleration: 0.,
                },
                None,
            )
        };
        let mut e = env();
        e.attack_length = 40;
        e.fade_length = 40;
        for (t, v) in [(0., 0.), (20., 0.5), (50., 1.), (80., 0.5)] {
            assert!(
                (shape(
                    FFEffectKind::Constant {
                        level: 32767,
                        envelope: e
                    },
                    t,
                    0.,
                    0.
                ) - v)
                    .abs()
                    < 0.001
            )
        }
        assert!(
            (shape(
                FFEffectKind::Ramp {
                    start_level: -32767,
                    end_level: 32767,
                    envelope: env()
                },
                25.,
                0.,
                0.
            ) + 0.5)
                .abs()
                < 0.001
        );
        assert!(
            (shape(
                FFEffectKind::Periodic {
                    waveform: FFWaveform::Sine,
                    period: 20,
                    magnitude: 32767,
                    offset: 0,
                    phase: 0,
                    envelope: env()
                },
                5.,
                0.,
                0.
            ) - 1.)
                .abs()
                < 0.001
        );
        let c = FFCondition {
            right_saturation: 65535,
            left_saturation: 65535,
            right_coefficient: 32767,
            left_coefficient: 32767,
            deadband: 0,
            center: 0,
        };
        assert_eq!(
            shape(FFEffectKind::Spring { condition: [c; 2] }, 0., 0.5, 0.),
            -0.5
        );
        assert_eq!(
            shape(FFEffectKind::Friction { condition: [c; 2] }, 0., 0., -0.4),
            1.
        );
    }
}
