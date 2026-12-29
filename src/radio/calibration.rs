// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Factory records are read through a 16-byte window. Selecting a page
//! starts a device operation, so finish each read before selecting another.
use super::{
    Mac, io,
    transport::{
        Destination, Port,
        Register::{Radio as Reg, System},
    },
};
use std::{thread::sleep, time::Duration};

struct Page<'a>(Port<'a>);

impl<'a> Page<'a> {
    fn select(bus: Port<'a>, offset: u16) -> io::Result<Self> {
        let selector = Reg(0x24);
        let busy = 1 << 30;
        selector.update(bus, 0x03ff00c0, busy | (u32::from(offset) << 16))?;
        selector.expect(bus, busy, 0)?;
        Ok(Self(bus))
    }

    fn word(&self, index: u16) -> io::Result<[u8; 4]> {
        Ok(Reg(0x28 + 4 * index).get(self.0)?.to_le_bytes())
    }

    fn pair(&self, index: u16) -> io::Result<[[u8; 4]; 2]> {
        Ok([self.word(index)?, self.word(index + 1)?])
    }
}

pub(super) fn address(bus: Port) -> io::Result<Mac> {
    let [[a, b, c, d], [e, f, ..]] = Page::select(bus, 0)?.pair(1)?;
    Ok(crate::usb::xbox_address([a, b, c, d, e, f]))
}

fn oscillator(nominal: u8, adjust: u8) -> u8 {
    let base = match nominal {
        0 | 255 => 20,
        n => n & 127,
    };
    let shift = match adjust {
        255 => 0,
        128..=254 => 128 - i16::from(adjust),
        n => i16::from(n),
    };
    (i16::from(base) + shift).clamp(0, 127) as u8
}

pub(super) fn trim(bus: Port) -> io::Result<()> {
    let [_, _, adjust, nominal] = Page::select(bus, 0x90)?.word(3)?;
    let base = match nominal {
        0 | 255 => Page::select(bus, 0x30)?.word(2)?[2],
        n => n,
    };
    System(0x114).update(bus, 0x7f00, u32::from(oscillator(base, adjust)) << 8)?;
    System(0x118).put(bus, 0x7f00)?;
    Reg(0x20).put(bus, 0x0091a7ff)
}

fn power(target: u8, correction: u8) -> u8 {
    let magnitude = correction & 63;
    match correction >> 6 {
        2 => target.saturating_sub(magnitude),
        3 => target.saturating_add(magnitude),
        _ => target,
    }
    .min(47)
}

// Each row shares a correction byte and starts a new calibration sweep.
const GROUPS: [(u8, usize, &[u8]); 7] = [
    (0, 1, &[1]),
    (0, 2, &[6]),
    (0, 3, &[11]),
    (1, 2, &[36, 40]),
    (1, 3, &[44, 48]),
    (2, 2, &[149, 153]),
    (2, 3, &[157, 161, 165]),
];

#[derive(Clone, Copy)]
struct Channel {
    number: u8,
    band: u8,
    power: u8,
}

impl Channel {
    fn select(self, bus: Port, sweep: bool) -> io::Result<()> {
        let options = u32::from_le_bytes([self.band, self.power, sweep.into(), 0]);
        bus.words(
            Destination::Channel,
            [self.number.into(), 257, 0, 0, options],
        )
    }
}

pub(super) fn filter(bus: Port, discovery: bool) -> io::Result<()> {
    Reg(0x1400).put(bus, if discovery { 0x014f13 } else { 0x017f17 })
}

pub(super) struct Tuning {
    channels: Vec<Channel>,
    selected: usize,
    preferred: u8,
}

impl Tuning {
    pub fn current(&self) -> u8 {
        self.channels[self.selected].number
    }

    pub fn alternatives(&self) -> impl Iterator<Item = u8> {
        self.channels[self.selected + 1..]
            .iter()
            .chain(&self.channels[..self.selected])
            .map(|ch| ch.number)
    }

    pub fn select(&mut self, bus: Port, channel: u8) -> io::Result<()> {
        let next = self
            .channels
            .iter()
            .position(|ch| ch.number == channel)
            .ok_or_else(|| io::Error::other("uncalibrated receiver channel"))?;
        self.channels[next].select(bus, false)?;
        self.selected = next;
        Ok(())
    }

    pub fn prefer_current(&mut self) {
        self.preferred = self.current();
    }

    pub fn restore_preferred(&mut self, bus: Port) -> io::Result<()> {
        if self.current() != self.preferred {
            self.select(bus, self.preferred)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn powers(&self) -> Vec<u8> {
        self.channels.iter().map(|c| c.power).collect()
    }

    pub fn scan(bus: Port) -> io::Result<Self> {
        filter(bus, true)?;
        let mut channels: Vec<Channel> = Vec::with_capacity(12);
        let mut selected = 0;
        for (band, correction, numbers) in GROUPS {
            let (page, index, target) = match band {
                0 => (0x50, 1, 0),
                1 => (0x60, 1, 1),
                _ => (0x70, 2, 1),
            };
            for (i, &number) in numbers.iter().enumerate() {
                let [_, record] = Page::select(bus, page)?.pair(index)?;
                let channel = Channel {
                    number,
                    band,
                    power: power(record[target], record[correction]),
                };
                channel.select(bus, i == 0)?;
                if !channels.is_empty() && channel.power > channels[selected].power {
                    selected = channels.len();
                }
                channels.push(channel);
            }
        }
        filter(bus, false)?;
        let best = channels[selected];
        best.select(bus, true)?;
        bus.power(false)?;
        sleep(Duration::from_millis(50));
        bus.power(true)?;
        best.select(bus, false)?;

        let mut list = [0; 15];
        list[..4].copy_from_slice(&[7, 1, best.number.into(), 11]);
        let others = channels.iter().filter(|c| c.number != best.number);
        for (word, c) in list[4..].iter_mut().zip(others) {
            *word = c.number.into();
        }
        bus.words(Destination::Adapter, list)?;
        println!("Radio calibrated, initial channel {}", best.number);
        Ok(Self {
            channels,
            selected,
            preferred: best.number,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn factory_byte_combinations() {
        for (convert, expected) in [
            (
                oscillator as fn(u8, u8) -> u8,
                "4517bfd9177ff822f6fc31d763cf814e65c3163a75fd283232e1e5c208e50250",
            ),
            (
                power,
                "800001c16b2ef995e433dffcdeeb4bab090756579117d1ae2b3e4705f0dfca2a",
            ),
        ] {
            let outputs: Vec<_> = (0..=255)
                .flat_map(|a| (0..=255).map(move |b| convert(a, b)))
                .collect();
            assert_eq!(crate::trust::fingerprint(&outputs), expected);
        }
    }
}
