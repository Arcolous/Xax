// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Class controls use the values and channel limits advertised by each endpoint.
use std::{
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

// H001861, wheel static configuration and state reports. The reported
// angle can differ from the request when a wheel has discrete stops.
pub struct WheelInfo {
    min: u16,
    max: u16,
    software: bool,
    physical: bool,
    pub power: Option<u8>,
    angle: u16,
    connections: u8,
    shifter: u8,
}

impl WheelInfo {
    pub fn new(config: &[u8], big_endian: bool) -> Self {
        let word = if big_endian {
            u16::from_be_bytes
        } else {
            u16::from_le_bytes
        };
        Self {
            min: word([config[5], config[6]]),
            max: word([config[7], config[8]]),
            software: config[10] & 0x40 != 0,
            physical: config[10] & 0x80 != 0,
            power: None,
            angle: 0,
            connections: 0,
            shifter: 0,
        }
    }

    pub fn update(&mut self, data: &[u8], big_endian: bool) {
        let word = if big_endian {
            u16::from_be_bytes
        } else {
            u16::from_le_bytes
        };
        self.shifter = data[11];
        self.angle = word([data[13], data[14]]);
        self.power = Some(data[15]);
        self.connections = data[16];
    }

    pub fn info(&self) -> String {
        let mut text = format!(
            "range={}..{} software={} physical={}",
            self.min, self.max, self.software, self.physical
        );
        if let Some(power) = self.power {
            let _ = write!(
                text,
                " angle={} power={power} shifter={} shifter_type={} max_gear={}",
                self.angle,
                self.shifter >> 5 != 0,
                self.shifter >> 5,
                self.shifter & 31
            );
            for (bit, name) in [
                (7, "throttle"),
                (6, "brake"),
                (5, "clutch"),
                (4, "handbrake"),
                (3, "powered"),
            ] {
                let _ = write!(text, " {name}={}", self.connections & (1 << bit) != 0);
            }
        }
        text
    }

    pub fn angle(&self, requested: &str, big_endian: bool) -> Result<[u8; 3], &'static str> {
        if !self.software || self.min == 0 || self.min >= self.max {
            return Err("wheel does not support software angle adjustment");
        }
        let angle = requested
            .parse::<u16>()
            .ok()
            .filter(|n| (self.min..=self.max).contains(n))
            .ok_or("angle outside the wheel's advertised range")?;
        let [a, b] = if big_endian {
            angle.to_be_bytes()
        } else {
            angle.to_le_bytes()
        };
        Ok([1, a, b])
    }
}

// H002109. Each button descriptor is independent, indexed and valid only
// for this connection. Never delay the normal input path for discovery.
pub struct ArcadeButtons(Vec<Option<u8>>);

impl ArcadeButtons {
    pub const REPORT_BYTES: usize = 18;

    pub fn new(count: u8) -> Self {
        Self(vec![None; usize::from(count)])
    }

    pub fn accept(&mut self, data: &[u8]) {
        if data.len() == Self::REPORT_BYTES
            && data[1] & 15 == 0
            && let Some(entry) = self.0.get_mut(usize::from(data[0]))
            && matches!(data[1] >> 4, 0 | 2..=13)
        {
            entry.get_or_insert(data[1] >> 4);
        }
    }

    pub fn info(&self) -> String {
        let names = [
            "none", "reserved", "menu", "view", "accept", "cancel", "x", "y", "up", "down", "left",
            "right", "next", "previous",
        ];
        self.0
            .iter()
            .enumerate()
            .map(|(index, value)| {
                format!(
                    "{index}={}",
                    value.map_or("unknown", |v| names[usize::from(v)])
                )
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub struct Lights {
    count: u8,
    gain: u8,
    descriptors: Vec<[u8; 6]>,
    last_sequence: Option<u8>,
    stopped: bool,
    due: Instant,
}
impl Lights {
    pub fn new(count: u8, gain: u8, now: Instant) -> Self {
        Self {
            count,
            gain,
            descriptors: Vec::new(),
            last_sequence: None,
            stopped: false,
            due: now + Duration::from_secs(2),
        }
    }
    pub fn pending(&self) -> Option<u8> {
        (!self.stopped && self.descriptors.len() < usize::from(self.count))
            .then_some(self.descriptors.len() as u8)
    }
    pub fn stop_discovery(&mut self) {
        self.stopped = true
    }
    pub fn expired(&self, now: Instant) -> bool {
        self.pending().is_some() && now >= self.due
    }
    pub fn accept(&mut self, sequence: u8, bytes: &[u8], now: Instant) -> Option<u8> {
        if self.pending().is_none() || self.last_sequence == Some(sequence) {
            return None;
        }
        let descriptor: [u8; 6] = bytes.try_into().ok()?;
        self.descriptors.push(descriptor);
        self.last_sequence = Some(sequence);
        self.due = now + Duration::from_secs(2);
        self.pending()
    }
    pub fn info(&self, args: &[&str]) -> Result<String, &'static str> {
        match args {
            [] => Ok(format!(
                "{} LEDs, {} discovered, maximum global gain {}{}",
                self.count,
                self.descriptors.len(),
                self.gain,
                if self.stopped {
                    " (discovery timed out)"
                } else {
                    ""
                }
            )),
            [index] => {
                let index = number(index)?;
                let [location, kind, r, g, b, gain] = *self
                    .descriptors
                    .get(usize::from(index))
                    .ok_or("unknown LED index")?;
                Ok(format!(
                    "LED {index} location {location} type {kind} red {r} green {g} blue {b} gain {gain}"
                ))
            }
            _ => Err("expected leds [index]"),
        }
    }
    pub fn set(&self, args: &[&str]) -> Result<Vec<u8>, &'static str> {
        let (gain, entries) = args
            .split_first()
            .ok_or("expected global gain and optional LED entries")?;
        let gain = number(gain)?;
        if gain > self.gain || !entries.len().is_multiple_of(4) || entries.len() > 32 {
            return Err("invalid global gain or LED entry count");
        }
        let mut payload = vec![0; 34];
        payload[0] = gain;
        payload[1] = (entries.len() / 4) as u8;
        for (entry, out) in entries
            .as_chunks::<4>()
            .0
            .iter()
            .zip(payload[2..].as_chunks_mut::<4>().0)
        {
            let index = number(entry[0])?;
            let [a, b, c] = [number(entry[1])?, number(entry[2])?, number(entry[3])?];
            let &[_, kind, red, green, blue, max] = self
                .descriptors
                .get(usize::from(index))
                .ok_or("unknown LED index")?;
            let valid = match kind {
                1 => a <= max && b == 0 && c == 0,
                2 => {
                    a <= max
                        && b & !((red != 0) as u8
                            | (((green != 0) as u8) << 1)
                            | (((blue != 0) as u8) << 2))
                            == 0
                        && c == 0
                }
                3 => a <= red && b <= green && c <= blue,
                _ => false,
            };
            if !valid {
                return Err("unsupported LED intensity or channel");
            }
            out.copy_from_slice(&[index, a, b, c]);
        }
        Ok(payload)
    }
}
fn number(s: &str) -> Result<u8, &'static str> {
    s.parse().map_err(|_| "expected an unsigned byte")
}

#[derive(PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Mutes {
    pub instance: u64,
    pub microphone: bool,
    pub speaker: bool,
    pub writable: bool,
    pub pending: bool,
}

pub struct Mixer {
    // PID.slot.index can be reused after a disconnect. A late menu click
    // must never unmute the replacement headset.
    pub instance: u64,
    report: Option<[u8; 8]>,
    pending_until: Option<Instant>,
}

impl Default for Mixer {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            instance: NEXT.fetch_add(1, Ordering::Relaxed),
            report: None,
            pending_until: None,
        }
    }
}

const VOLUMES: [&str; 4] = ["speaker", "balance", "microphone", "sidetone"];
impl Mixer {
    pub fn microphone_muted(&self) -> bool {
        self.report.is_some_and(|r| r[1] & 1 != 0)
    }

    pub fn speaker_muted(&self) -> bool {
        self.report.is_some_and(|r| r[1] & 2 != 0)
    }

    pub fn mutes(&self, now: Instant) -> Option<Mutes> {
        let flags = self.report?[1];
        Some(Mutes {
            instance: self.instance,
            microphone: self.microphone_muted(),
            speaker: self.speaker_muted(),
            writable: flags & 128 != 0,
            pending: self.pending_until.is_some_and(|due| now < due),
        })
    }

    pub fn update(&mut self, data: &[u8]) -> bool {
        let Ok(report) = <[u8; 8]>::try_from(data) else {
            return false;
        };
        if report[0] != 3 || report[2..6].iter().any(|x| x & 127 > 100) {
            return false;
        }
        self.report = Some(report);
        self.pending_until = None;
        true
    }
    // Only a controller jack has its two gains managed by the desktop.
    // Leave physical headset knobs, mute bits, balance and sidetone alone.
    pub fn desktop_levels(&self) -> [u8; 2] {
        // A read-only gain still applies in hardware. Don't attenuate it
        // again in software, including the read-only startup defaults.
        self.report.map_or([100; 2], |r| {
            [r[4], r[2]].map(|level| if level & 128 != 0 { level & 127 } else { 100 })
        })
    }

    pub fn desktop_gain(
        &mut self,
        microphone: bool,
        speaker: bool,
        now: Instant,
    ) -> Option<[u8; 8]> {
        let mut report = self.report?;
        // Preserve zero (intentional silence) and every read-only field.
        let mut changed = false;
        for (index, active) in [(2, speaker), (4, microphone)] {
            if active && report[index] & 128 != 0 && (1..100).contains(&(report[index] & 127)) {
                report[index] = 100;
                changed = true;
            }
        }
        changed.then(|| self.request(report, now))
    }

    pub fn info(&self) -> Result<String, &'static str> {
        let r = self.report.ok_or("waiting for the headset volume report")?;
        let mut s = format!(
            "microphone-mute={} speaker-mute={} headset-detected={} mute-writable={}",
            u8::from(self.microphone_muted()),
            u8::from(self.speaker_muted()),
            (r[1] >> 2) & 1,
            r[1] & 128 != 0
        );
        for (name, value) in VOLUMES.iter().zip(&r[2..6]) {
            let _ = write!(
                s,
                " {name}={} ({})",
                value & 127,
                if value & 128 != 0 {
                    "writable"
                } else {
                    "read-only"
                }
            );
        }
        Ok(s)
    }
    pub fn set(
        &mut self,
        name: &str,
        value: &str,
        stereo: bool,
        now: Instant,
    ) -> Result<[u8; 8], &'static str> {
        if self.pending_until.is_some_and(|due| now < due) {
            return Err("waiting for the headset to report the previous change");
        }
        let mut r = self.report.ok_or("waiting for the headset volume report")?;
        let value = number(value)?;
        let (index, bits) = match name {
            "microphone-mute" | "speaker-mute" if value <= 1 => {
                let bit = if name == "microphone-mute" { 1 } else { 2 };
                (1, (r[1] & 127 & !bit) | if value == 1 { bit } else { 0 })
            }
            "balance" if !stereo => return Err("mono headset balance is read-only"),
            name if value <= 100 => (
                2 + VOLUMES
                    .iter()
                    .position(|s| *s == name)
                    .ok_or("unknown mixer field or invalid mute value")?,
                value,
            ),
            _ => return Err("volume must be between 0 and 100"),
        };
        if r[index] & 128 == 0 {
            return Err("headset marks this field read-only");
        }
        r[index] = bits;
        Ok(self.request(r, now))
    }

    fn request(&mut self, mut r: [u8; 8], now: Instant) -> [u8; 8] {
        for v in &mut r[1..6] {
            *v &= 127
        }
        r[6..].fill(0);
        self.pending_until = Some(now + Duration::from_secs(1));
        r
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn each_led_type_obeys_its_advertised_limits() {
        let now = Instant::now();
        let mut leds = Lights::new(3, 12, now);
        assert_eq!(leds.accept(5, &[1, 1, 255, 100, 0, 10], now), Some(1));
        assert_eq!(leds.accept(5, &[1, 1, 255, 100, 0, 10], now), None);
        assert_eq!(leds.pending(), Some(1));
        assert_eq!(leds.accept(6, &[2, 2, 1, 0, 1, 5], now), Some(2));
        assert_eq!(leds.accept(7, &[3, 3, 50, 72, 9, 0], now), None);
        let bytes = leds
            .set(&[
                "12", "0", "10", "0", "0", "1", "5", "5", "0", "2", "50", "72", "9",
            ])
            .unwrap();
        assert_eq!(bytes.len(), 34);
        assert_eq!(
            &bytes[..14],
            &[12, 3, 0, 10, 0, 0, 1, 5, 5, 0, 2, 50, 72, 9]
        );
        assert!(leds.set(&["13"]).is_err());
        for args in [
            ["0", "0", "11", "0", "0"],
            ["0", "1", "1", "2", "0"],
            ["0", "2", "1", "2", "10"],
            ["0", "3", "0", "0", "0"],
        ] {
            assert!(leds.set(&args).is_err())
        }
        assert!(leds.info(&["2"]).unwrap().contains("green 72"));
        let mut timed = Lights::new(1, 0, now);
        assert_eq!(timed.accept(1, &[0; 5], now), None);
        assert!(timed.expired(now + Duration::from_secs(2)));
    }
    #[test]
    fn mixer_respects_permissions_and_reports_actual_device_values() {
        let now = Instant::now();
        let mut m = Mixer::default();
        assert!(m.set("speaker", "20", true, now).is_err());
        assert!(!m.update(&[3, 4, 101, 0, 0, 0, 0, 0]));
        assert!(m.update(&[3, 0x84, 148, 128, 35, 130, 0, 0]));
        assert!(m.set("balance", "50", false, now).is_err());
        assert!(m.set("microphone", "20", true, now).is_err());
        assert_eq!(
            m.set("microphone-mute", "1", true, now).unwrap(),
            [3, 5, 20, 0, 35, 2, 0, 0]
        );
        assert!(m.set("speaker", "50", true, now).is_err());
        assert!(m.update(&[3, 0x85, 152, 128, 35, 130, 0, 0]));
        assert!(m.info().unwrap().contains("speaker=24 (writable)"));
        assert_eq!(
            m.set("balance", "100", true, now).unwrap(),
            [3, 5, 24, 100, 35, 2, 0, 0]
        );
    }
}
