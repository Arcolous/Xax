// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Class-specific input fields from Microsoft's wheel, flight and arcade stick specifications.
use crate::metadata::Layout;
use evdev::{AbsoluteAxisCode as Axis, AbsoluteAxisEvent, InputEvent, KeyCode as Key, KeyEvent};

pub struct Controls {
    pub axes: Vec<Field>,
    pub motors: u8,
    pub force_mask: u8,
    pub buttons: Vec<(usize, Key)>,
}

pub struct Field {
    pub code: Axis,
    offset: usize,
    format: Format,
    pub min: i32,
    pub max: i32,
}

#[derive(Clone, Copy)]
enum Format {
    Byte,
    Word,
    Signed,
    Pitch,
    Gear,
}

impl Controls {
    pub fn parse(layout: Layout, data: &[u8]) -> Option<Self> {
        let mut controls = Self {
            axes: Vec::new(),
            motors: 0,
            force_mask: 0,
            buttons: Vec::new(),
        };
        let mut axis = |code, offset, format, min, max| {
            controls.axes.push(Field {
                code,
                offset,
                format,
                min,
                max,
            })
        };
        let (extras, bit_offset) = match layout {
            Layout::Wheel => {
                let config = data.first_chunk::<11>()?;
                if config[..3].contains(&0) || config[..4].iter().any(|n| *n > 16) || config[4] > 8
                {
                    return None;
                }
                for (i, code) in [
                    Axis::ABS_WHEEL,
                    Axis::ABS_GAS,
                    Axis::ABS_BRAKE,
                    Axis::ABS_Z,
                    Axis::ABS_RZ,
                ]
                .into_iter()
                .enumerate()
                {
                    let bits = config[i];
                    if bits > 0 {
                        axis(
                            code,
                            2 + 2 * i,
                            if i == 4 { Format::Byte } else { Format::Word },
                            0,
                            (1 << bits) - 1,
                        );
                    }
                }
                controls.force_mask = config[9] & 127;
                controls.motors = match config[10] & 7 {
                    1 | 3 => 1,
                    2 | 4 => 2,
                    _ => 0,
                };
                if config[10] & 8 != 0 {
                    axis(Axis::ABS_MISC, 12, Format::Gear, -1, 31);
                }
                (0, 0)
            }
            Layout::Arcade => {
                let &[buttons, _, motors, bits] = data.first_chunk()?;
                if buttons > 32 || motors > 2 || bits > 16 {
                    return None;
                }
                controls.motors = motors;
                if bits > 0 {
                    for (code, offset) in [(Axis::ABS_X, 2), (Axis::ABS_Y, 4)] {
                        axis(code, offset, Format::Word, 0, (1 << bits) - 1);
                    }
                }
                (buttons, 18 * 8)
            }
            Layout::Flight => {
                let &[buttons, axes, _, _] = data.first_chunk()?;
                if buttons > 64 || axes > 12 {
                    return None;
                }
                controls
                    .buttons
                    .extend([(16, Key::BTN_TRIGGER), (17, Key::BTN_THUMB)]);
                axis(Axis::ABS_X, 11, Format::Signed, -32768, 32767);
                axis(Axis::ABS_Y, 13, Format::Pitch, -32768, 32767);
                axis(Axis::ABS_RUDDER, 15, Format::Signed, -32768, 32767);
                axis(Axis::ABS_THROTTLE, 17, Format::Word, 0, 65535);
                for (i, code) in [
                    Axis::ABS_Z,
                    Axis::ABS_RX,
                    Axis::ABS_RY,
                    Axis::ABS_RZ,
                    Axis::ABS_WHEEL,
                    Axis::ABS_GAS,
                    Axis::ABS_BRAKE,
                    Axis::ABS_HAT1X,
                    Axis::ABS_HAT1Y,
                    Axis::ABS_HAT2X,
                    Axis::ABS_HAT2Y,
                    Axis::ABS_MISC,
                ]
                .into_iter()
                .take(axes.into())
                .enumerate()
                {
                    axis(code, 19 + 2 * i, Format::Word, 0, 65535);
                }
                (buttons, 3 * 8)
            }
            _ => return None,
        };
        // Use distinct Linux button codes for all 64 slots, including on kernels
        // that only name forty BTN_TRIGGER_HAPPY codes.
        let extra_codes = (0..40)
            .map(|n| Key(Key::BTN_TRIGGER_HAPPY1.0 + n))
            .chain((0..10).map(|n| Key(Key::BTN_0.0 + n)))
            .chain([
                Key::BTN_TOP,
                Key::BTN_TOP2,
                Key::BTN_PINKIE,
                Key::BTN_BASE,
                Key::BTN_BASE2,
                Key::BTN_BASE3,
                Key::BTN_BASE4,
                Key::BTN_BASE5,
                Key::BTN_BASE6,
                Key::BTN_DEAD,
                Key::BTN_THUMB2,
                Key::BTN_C,
                Key::BTN_Z,
                Key::BTN_TL2,
            ]);
        controls.buttons.extend(
            extra_codes
                .take(extras.into())
                .enumerate()
                .map(|(i, code)| (bit_offset + i, code)),
        );
        Some(controls)
    }

    pub fn report(
        &self,
        data: &[u8],
        big_endian: bool,
        events: &mut Vec<InputEvent>,
    ) -> Option<()> {
        for &(bit, code) in &self.buttons {
            events.push(*KeyEvent::new(
                code,
                ((data.get(bit / 8)? >> (bit % 8)) & 1).into(),
            ));
        }
        for field in &self.axes {
            let bytes = data.get(field.offset..)?;
            let value = match field.format {
                Format::Byte => i32::from(*bytes.first()?),
                Format::Gear => match *bytes.first()? {
                    255 => -1,
                    gear => i32::from(gear),
                },
                format => {
                    let raw = *bytes.first_chunk()?;
                    let word = if big_endian {
                        u16::from_be_bytes(raw)
                    } else {
                        u16::from_le_bytes(raw)
                    };
                    match format {
                        Format::Pitch => i32::from(!(word as i16)),
                        Format::Signed => i32::from(word as i16),
                        _ => i32::from(word),
                    }
                }
            };
            events.push(*AbsoluteAxisEvent::new(
                field.code,
                value.clamp(field.min, field.max),
            ));
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_reports_use_only_configured_controls() {
        let wheel = Controls::parse(Layout::Wheel, &[10, 8, 8, 0, 0, 0, 0, 0, 0, 0, 8]).unwrap();
        assert_eq!(wheel.axes.len(), 4);
        let mut data = [0; 17];
        data[2..4].copy_from_slice(&1023u16.to_le_bytes());
        data[12] = 255;
        let mut events = Vec::new();
        wheel.report(&data, false, &mut events).unwrap();
        assert!(events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_WHEEL, 1023)));
        assert!(events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_MISC, -1)));

        let flight = Controls::parse(Layout::Flight, &[64, 12, 0, 0]).unwrap();
        assert_eq!(
            flight
                .buttons
                .iter()
                .map(|p| p.1.0)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            66
        );
        let mut data = [0; 43];
        data[10] = 128;
        data[41..].copy_from_slice(&65533u16.to_le_bytes());
        events.clear();
        flight.report(&data, false, &mut events).unwrap();
        assert!(events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_MISC, 65533)));
        assert!(events.contains(&*KeyEvent::new(flight.buttons[65].1, 1)));

        let arcade = Controls::parse(Layout::Arcade, &[32, 0, 2, 12]).unwrap();
        let mut data = [0; 22];
        data[21] = 128;
        data[4..6].copy_from_slice(&3852u16.to_le_bytes());
        events.clear();
        arcade.report(&data, false, &mut events).unwrap();
        assert!(events.contains(&*AbsoluteAxisEvent::new(Axis::ABS_Y, 3852)));
        assert!(events.contains(&*KeyEvent::new(Key::BTN_TRIGGER_HAPPY32, 1)));
        assert!(Controls::parse(Layout::Flight, &[65, 12, 0, 0]).is_none());
        assert!(Controls::parse(Layout::Arcade, &[32, 0, 0, 17]).is_none());
        assert!(Controls::parse(Layout::Wheel, &[0; 11]).is_none());
    }
}
