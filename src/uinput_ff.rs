// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Complete uinput force-feedback requests before applying them to local state.
//! evdev 0.13 drops both condition records for FF_DAMPER and FF_INERTIA.
use crate::wheel::Wheel;
use evdev::{FFCondition, FFEffectCode as Code, FFEffectData, FFEffectKind as Kind, FFWaveform};
use nix::{errno::Errno, libc};
use std::{io, os::fd::AsRawFd};

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct Rumble {
    pub magnitudes: [u16; 2],
    pub delay: u16,
    pub length: u16,
}

nix::ioctl_readwrite!(begin_upload, b'U', 200, libc::uinput_ff_upload);
nix::ioctl_write_ptr!(end_upload, b'U', 201, libc::uinput_ff_upload);

nix::ioctl_readwrite!(begin_erase, b'U', 202, libc::uinput_ff_erase);
nix::ioctl_write_ptr!(end_erase, b'U', 203, libc::uinput_ff_erase);

// uinput returns EINVAL when a queued request has timed out or was canceled.
fn pending<T>(result: nix::Result<T>) -> io::Result<Option<T>> {
    match result {
        Err(Errno::EINVAL) => Ok(None),
        result => result.map(Some).map_err(Into::into),
    }
}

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
pub fn upload(
    dev: &impl AsRawFd,
    request_id: i32,
    wheel: Option<&mut Wheel>,
    effect: &mut Option<Rumble>,
) -> io::Result<()> {
    // uinput fills the inline structure for this request ID.
    let mut request: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
    request.request_id = request_id as u32;
    if pending(unsafe { begin_upload(dev.as_raw_fd(), &mut request) })?.is_some() {
        complete_upload(&mut request, wheel, effect, |r| unsafe {
            end_upload(dev.as_raw_fd(), r)
        })?;
    }
    Ok(())
}

fn complete_upload(
    request: &mut libc::uinput_ff_upload,
    wheel: Option<&mut Wheel>,
    effect: &mut Option<Rumble>,
    acknowledge: impl FnOnce(&libc::uinput_ff_upload) -> nix::Result<i32>,
) -> io::Result<()> {
    let prepared = decode(&request.effect).and_then(|(data, condition)| {
        let slot = match &wheel {
            Some(wheel) => wheel.upload_slot(request.effect.id, data, condition)?,
            None if matches!(data.kind, Kind::Rumble { .. }) => 0,
            None => return Err(libc::EINVAL),
        };
        Ok((slot, data, condition))
    });
    match prepared {
        Ok((slot, _, _)) => {
            request.effect.id = slot as i16;
            request.retval = 0;
        }
        Err(errno) => request.retval = -errno,
    }
    if pending(acknowledge(request))?.is_some()
        && let Ok((slot, data, condition)) = prepared
    {
        if let Some(wheel) = wheel {
            wheel.store(slot, data, condition);
        } else if let Kind::Rumble {
            strong_magnitude,
            weak_magnitude,
        } = data.kind
        {
            *effect = Some(Rumble {
                magnitudes: [strong_magnitude, weak_magnitude],
                delay: data.replay.delay,
                length: data.replay.length,
            });
        }
    }
    Ok(())
}

pub fn erase(dev: &impl AsRawFd, request_id: i32) -> io::Result<Option<u32>> {
    let mut request: libc::uinput_ff_erase = unsafe { std::mem::zeroed() };
    request.request_id = request_id as u32;
    if pending(unsafe { begin_erase(dev.as_raw_fd(), &mut request) })?.is_none() {
        return Ok(None);
    }
    request.retval = 0;
    Ok(pending(unsafe { end_erase(dev.as_raw_fd(), &request) })?.map(|_| request.effect_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stale_requests_leave_effects_unchanged_and_later_requests_succeed() -> io::Result<()> {
        use std::time::Instant;
        let mut request: libc::uinput_ff_upload = unsafe { std::mem::zeroed() };
        request.effect.type_ = Code::FF_RUMBLE.0;
        unsafe {
            request
                .effect
                .u
                .as_mut_ptr()
                .cast::<libc::ff_rumble_effect>()
                .write_unaligned(libc::ff_rumble_effect {
                    strong_magnitude: u16::MAX,
                    weak_magnitude: 0,
                });
        }
        let mut gamepad = None;
        complete_upload(&mut request, None, &mut gamepad, |_| Err(Errno::EINVAL))?;
        assert!(gamepad.is_none());
        let error =
            complete_upload(&mut request, None, &mut gamepad, |_| Err(Errno::ENODEV)).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
        assert!(gamepad.is_none());
        let accepted = |r: &libc::uinput_ff_upload| {
            assert_eq!((r.effect.id, r.retval), (0, 0));
            Ok(0)
        };
        complete_upload(&mut request, None, &mut gamepad, accepted)?;
        assert!(gamepad.is_some());

        let now = Instant::now();
        let mut wheel = Wheel::new(0, 2, now);
        complete_upload(&mut request, Some(&mut wheel), &mut None, accepted)?;
        // Attempt to replace playing vibration with silence after its caller has gone.
        wheel.play(0, 1, now);
        request.effect.u.fill(0);
        complete_upload(&mut request, Some(&mut wheel), &mut None, |_| {
            Err(Errno::EINVAL)
        })?;
        assert_eq!(wheel.tick(now, true), [(10, vec![3, 255, 0])]);
        Ok(())
    }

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
