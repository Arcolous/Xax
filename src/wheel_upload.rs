//! Preserve EVIOCSFF conditional parameters for all four Linux condition types.
//! evdev 0.13 drops both condition records for FF_DAMPER and FF_INERTIA.
use crate::wheel::Wheel;
use evdev::{FFCondition, FFEffectCode as Code, FFEffectData, FFEffectKind as Kind, FFWaveform};
use nix::libc;
use std::{io, os::fd::AsRawFd};

nix::ioctl_readwrite!(begin_upload, b'U', 200, libc::uinput_ff_upload);
nix::ioctl_write_ptr!(end_upload, b'U', 201, libc::uinput_ff_upload);

fn decode(raw: &libc::ff_effect) -> Result<(FFEffectData, Option<FFCondition>), i32> {
    let payload = raw.u.as_ptr();
    let mut derivative = None;
    // The kernel supplies the Linux input.h union and its active type. Each
    // read copies a fixed-size member; custom effect pointers are never used.
    let kind = unsafe {
        match Code(raw.type_) {
            Code::FF_CONSTANT => {
                let c = payload.cast::<libc::ff_constant_effect>().read_unaligned();
                Kind::Constant {
                    level: c.level,
                    envelope: c.envelope.into(),
                }
            }
            Code::FF_RAMP => {
                let r = payload.cast::<libc::ff_ramp_effect>().read_unaligned();
                Kind::Ramp {
                    start_level: r.start_level,
                    end_level: r.end_level,
                    envelope: r.envelope.into(),
                }
            }
            Code::FF_PERIODIC => {
                let p = payload.cast::<libc::ff_periodic_effect>().read_unaligned();
                let waveform = match Code(p.waveform) {
                    Code::FF_SQUARE => FFWaveform::Square,
                    Code::FF_SINE => FFWaveform::Sine,
                    Code::FF_TRIANGLE => FFWaveform::Triangle,
                    Code::FF_SAW_UP => FFWaveform::SawUp,
                    Code::FF_SAW_DOWN => FFWaveform::SawDown,
                    _ => return Err(libc::EOPNOTSUPP),
                };
                Kind::Periodic {
                    waveform,
                    period: p.period,
                    magnitude: p.magnitude,
                    offset: p.offset,
                    phase: p.phase,
                    envelope: p.envelope.into(),
                }
            }
            code @ (Code::FF_DAMPER | Code::FF_INERTIA | Code::FF_SPRING | Code::FF_FRICTION) => {
                let condition = payload
                    .cast::<[libc::ff_condition_effect; 2]>()
                    .read_unaligned()
                    .map(FFCondition::from);
                match code {
                    Code::FF_SPRING => Kind::Spring { condition },
                    Code::FF_FRICTION => Kind::Friction { condition },
                    Code::FF_DAMPER => {
                        derivative = Some(condition[0]);
                        Kind::Damper
                    }
                    _ => {
                        derivative = Some(condition[0]);
                        Kind::Inertia
                    }
                }
            }
            Code::FF_RUMBLE => {
                let r = payload.cast::<libc::ff_rumble_effect>().read_unaligned();
                Kind::Rumble {
                    strong_magnitude: r.strong_magnitude,
                    weak_magnitude: r.weak_magnitude,
                }
            }
            _ => return Err(libc::EOPNOTSUPP),
        }
    };
    Ok((
        FFEffectData {
            direction: raw.direction,
            trigger: raw.trigger.into(),
            replay: raw.replay.into(),
            kind,
        },
        derivative,
    ))
}
pub fn handle(dev: &impl AsRawFd, request_id: i32, wheel: &mut Wheel) -> io::Result<()> {
    // This ioctl structure contains only integers and an inline byte union.
    let mut request: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
    request.request_id = request_id as u32;
    unsafe {
        begin_upload(dev.as_raw_fd(), &mut request)?;
    }
    match decode(&request.effect).and_then(|(data, c)| wheel.upload(request.effect.id, data, c)) {
        Ok(id) => {
            request.effect.id = id;
            request.retval = 0;
        }
        Err(errno) => request.retval = -errno,
    }
    unsafe {
        end_upload(dev.as_raw_fd(), &request)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn linux_damping_and_inertia_keep_both_directions_and_saturation() {
        let mut raw: libc::ff_effect = unsafe { std::mem::zeroed() };
        let c = libc::ff_condition_effect {
            right_saturation: 123,
            left_saturation: 456,
            right_coeff: -100,
            left_coeff: 100,
            deadband: 5,
            center: -15,
        };
        // Populate the native Linux condition union as EVIOCSFF does.
        unsafe {
            raw.u
                .as_mut_ptr()
                .cast::<[libc::ff_condition_effect; 2]>()
                .write_unaligned([c, c])
        };
        for code in [Code::FF_DAMPER, Code::FF_INERTIA] {
            raw.type_ = code.0;
            let (effect, condition) = decode(&raw).unwrap();
            assert_eq!(Code::from(effect.kind), code);
            let c = condition.unwrap();
            assert_eq!(
                (
                    c.right_saturation,
                    c.left_saturation,
                    c.right_coefficient,
                    c.left_coefficient,
                    c.deadband,
                    c.center
                ),
                (123, 456, -100, 100, 5, -15)
            );
        }
    }
}
