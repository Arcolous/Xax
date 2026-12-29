// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Layout {
    Gamepad,
    Navigation,
    Flight,
    Wheel,
    Arcade,
    Chatpad,
    Headset,
    Unbound,
}

impl Layout {
    pub fn configuration(self) -> Option<(u8, &'static [u8], u8)> {
        match self {
            Self::Flight => Some((0, &[], 0)),
            Self::Wheel => Some((10, &[0, 0, 0], 0x21)),
            Self::Arcade => Some((10, &[0x21], 0x21)),
            _ => None,
        }
    }
    pub fn minimum(self, maximum: usize) -> usize {
        match self {
            Self::Gamepad => 14,
            Self::Navigation => 2,
            Self::Flight => 43,
            Self::Wheel => 17,
            // H002109 advertises 16 bytes in its metadata example. Only
            // the full table 3.10 layout includes the raw button bitmap.
            Self::Arcade if maximum == 16 => 16,
            Self::Arcade => 22,
            Self::Chatpad | Self::Headset | Self::Unbound => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Paddles {
    Original,
    Inline(usize),
    Separate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Profile {
    pub layout: Layout,
    pub paddles: Option<Paddles>,
    pub input_max: usize,
    pub config_max: usize,
    pub big_endian: bool,
    pub audio_range: Option<(usize, usize)>,
    pub hid_range: Option<(usize, usize)>,
    pub security: bool,
    #[serde(default)]
    pub extended_commands: bool,
    pub guide: bool,
    pub led: bool,
    pub rumble: bool,
    pub wheel_force: bool,
    pub flight_leds: bool,
    pub share: bool,
    pub overflow_share: bool,
    pub overflow_max: usize,
    pub dli: bool,
}

pub const SHARE_BYTES: usize = 18;
pub const DLI_BYTES: usize = 8;
pub const SPLIT_PADDLE_BYTES: usize = 17;

fn required_extensions(share: bool, dli: bool) -> usize {
    if share {
        SHARE_BYTES + DLI_BYTES * usize::from(dli)
    } else {
        0
    }
}

impl Profile {
    pub fn standard_bytes(&self) -> usize {
        self.layout.minimum(self.input_max)
    }

    // A DLI interface alone does not guarantee a timestamp on every
    // report. The combined Share + DLI layout needs both for map alignment.
    pub fn has_timestamp(&self, len: usize) -> bool {
        self.dli && len >= self.standard_bytes() + SHARE_BYTES * usize::from(self.share) + DLI_BYTES
    }

    // MS-GIPUSB 3.1.5.6.1.2-3. Only the vendor data between the standard
    // controls and the extensions may vary. Keep the original Elite's
    // mapped/raw pair intact and the inline Elite's Share boundary fixed.
    pub fn accepts_main_input(&self, len: usize) -> bool {
        let base = self.standard_bytes();
        if base == 0
            || len > self.input_max
            || len < base + required_extensions(self.share, self.dli)
        {
            return false;
        }
        match self.paddles {
            Some(Paddles::Original) => len == 29,
            Some(Paddles::Inline(_)) if self.share => len == self.input_max,
            _ => true,
        }
    }

    pub fn accepts_overflow(&self, len: usize) -> bool {
        self.overflow_share && (SHARE_BYTES..=self.overflow_max).contains(&len)
    }
}

const SHARE: [u8; 16] = [
    0xfe, 0xd2, 0xdd, 0xec, 0x87, 0xd3, 0x94, 0x42, 0xbd, 0x96, 0x1a, 0x71, 0x2e, 0x3d, 0xc7, 0x7d,
];
const OVERFLOW_SHARE: [u8; 16] = [
    0xd0, 0x4b, 0x7d, 0x13, 0x47, 0x93, 0x72, 0x44, 0xaa, 0x26, 0x8c, 0x34, 0xa0, 0x8f, 0xf9, 0xbd,
];
const DLI: [u8; 16] = [
    0x6b, 0xe5, 0xf2, 0x87, 0xbb, 0xc3, 0xb1, 0x49, 0x82, 0x65, 0xff, 0xff, 0xf3, 0x77, 0x99, 0xee,
];

fn word(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Malformed,
    Unsupported(&'static str),
}
impl Error {
    pub fn message(self) -> &'static str {
        match self {
            Self::Malformed => "invalid GIP metadata",
            Self::Unsupported(reason) => reason,
        }
    }
}
impl std::fmt::Display for Error {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(self.message())
    }
}
type ParseResult<T> = Result<T, Error>;
use Error::{Malformed, Unsupported};

/// Offsets in DeviceMetadata are relative to that block, not the outer header.
/// Stop each list at the next section so a bad count cannot borrow its bytes.
struct DeviceMetadata<'a> {
    bytes: &'a [u8],
    offsets: [usize; 7],
}
impl<'a> DeviceMetadata<'a> {
    fn parse(bytes: &'a [u8]) -> ParseResult<Self> {
        bytes.get(..22).ok_or(Malformed)?;
        let mut offsets = [0; 7];
        for (i, offset) in offsets.iter_mut().enumerate() {
            *offset = usize::from(word(bytes, 2 + i * 2).ok_or(Malformed)?);
            if *offset != 0 && !(22..bytes.len()).contains(offset) {
                return Err(Malformed);
            }
        }
        Ok(Self { bytes, offsets })
    }
    fn section(&self, index: usize) -> ParseResult<(usize, &'a [u8])> {
        let start = self.offsets[index];
        if start == 0 {
            return Ok((0, &[]));
        }
        let end = self
            .offsets
            .iter()
            .copied()
            .filter(|&n| n > start)
            .min()
            .unwrap_or(self.bytes.len());
        let (&count, rest) = self.bytes[start..end].split_first().ok_or(Malformed)?;
        Ok((count.into(), rest))
    }
    fn list(&self, index: usize, width: usize) -> ParseResult<&'a [u8]> {
        let (count, data) = self.section(index)?;
        data.get(..count * width).ok_or(Malformed)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Message {
    pub command: u8,
    pub maximum: usize,
    pub big_endian: bool,
    pub reliable: bool,
    pub sequenced: bool,
    pub upstream: bool,
    pub downstream: bool,
}

#[derive(Default)]
pub struct Messages(pub Vec<Message>);

impl Messages {
    pub fn upstream(&self, cmd: u8) -> Option<&Message> {
        self.0.iter().find(|m| m.command == cmd && m.upstream)
    }
    pub fn downstream(&self, cmd: u8) -> Option<&Message> {
        self.0.iter().find(|m| m.command == cmd && m.downstream)
    }
}

#[cfg(test)]
pub fn profile(blob: &[u8], hardware: (u16, u16), version: (u16, u16)) -> ParseResult<Profile> {
    parse(blob, hardware, version).map(|(profile, _)| profile)
}

pub fn parse(
    blob: &[u8],
    hardware: (u16, u16),
    (major, minor): (u16, u16),
) -> ParseResult<(Profile, Messages)> {
    if word(blob, 2).ok_or(Malformed)? != 1 {
        return Err(Unsupported("unsupported GIP metadata version"));
    }
    let header = usize::from(word(blob, 0).ok_or(Malformed)?);
    if header < 16 || usize::from(word(blob, 14).ok_or(Malformed)?) != blob.len() {
        return Err(Malformed);
    }
    let body = blob.get(header..).ok_or(Malformed)?;
    let size = usize::from(word(body, 0).ok_or(Malformed)?);
    let (device, mut messages) = body.split_at_checked(size).ok_or(Malformed)?;
    let device = DeviceMetadata::parse(device)?;
    if !device
        .list(0, 4)?
        .as_chunks::<4>()
        .0
        .iter()
        .any(|v| word(v, 0) == Some(major) && word(v, 2) == Some(minor))
    {
        return Err(Unsupported(
            "metadata does not cover the announced firmware",
        ));
    }
    let count = *messages.split_off_first().ok_or(Malformed)?;
    let mut contracts = Vec::with_capacity(count.into());
    for _ in 0..count {
        let size = usize::from(word(messages, 0).ok_or(Malformed)?);
        let (msg, rest) = messages.split_at_checked(size).ok_or(Malformed)?;
        messages = rest;
        if msg.len() < 23 {
            return Err(Malformed);
        }
        let len = usize::from(word(msg, 3).ok_or(Malformed)?);
        let flags = msg[7];
        contracts.push(Message {
            command: msg[2],
            maximum: len,
            big_endian: flags & 1 != 0,
            reliable: flags & 2 != 0,
            sequenced: flags & 4 != 0,
            upstream: flags & 0x30 != 0,
            downstream: flags & 0x28 != 0,
        });
    }
    let contracts = Messages(contracts);
    let input = contracts.upstream(0x20);
    let input_max = input.map_or(0, |m| m.maximum);
    let interfaces = device.list(5, 16)?;
    let has = |guid: &[u8; 16]| interfaces.as_chunks::<16>().0.contains(guid);
    let share = has(&SHARE);
    let dli = has(&DLI);
    let extensions = required_extensions(share, dli);
    let (count, mut names) = device.section(4)?;
    let mut recognized = false;
    let mut layout = None;
    for _ in 0..count {
        let len = usize::from(word(names, 0).ok_or(Malformed)?);
        let (name, rest) = names[2..].split_at_checked(len).ok_or(Malformed)?;
        names = rest;
        let candidate = match name {
            b"Windows.Xbox.Input.Headset" | b"Windows.Xbox.Input.CustomAudio" => {
                Some(Layout::Headset)
            }
            b"Windows.Xbox.Input.Chatpad" => Some(Layout::Chatpad),
            b"Microsoft.Xbox.Input.FlightStick" => Some(Layout::Flight),
            b"Microsoft.Xbox.Input.Wheel" | b"Windows.Xbox.Input.Wheel" => Some(Layout::Wheel),
            b"Microsoft.Xbox.Input.ArcadeStick" | b"Windows.Xbox.Input.ArcadeStick" => {
                Some(Layout::Arcade)
            }
            b"Windows.Xbox.Input.Gamepad" | b"Windows.Xbox.Input.GamepadEmu" => {
                Some(Layout::Gamepad)
            }
            b"Windows.Xbox.Input.NavigationController" => Some(Layout::Navigation),
            _ => None,
        };
        // PreferredTypes lists handlers in priority order. A known name
        // is only usable when its controls fit the declared input report.
        if let Some(candidate) = candidate {
            recognized = true;
            if input_max >= candidate.minimum(input_max) + extensions {
                layout.get_or_insert(candidate);
            }
        }
    }
    if recognized && layout.is_none() {
        return Err(Unsupported("missing compatible upstream input report"));
    }
    let layout = layout.unwrap_or(Layout::Unbound);
    let inbound = device.list(2, 1)?;
    let outbound = device.list(3, 1)?;
    if !outbound.contains(&5) {
        return Err(Unsupported("device does not advertise Set Device State"));
    }
    let mut profile = Profile {
        layout,
        paddles: None,
        guide: inbound.contains(&7),
        security: inbound.contains(&6) && outbound.contains(&6),
        extended_commands: inbound.contains(&crate::gip::EXTENDED)
            && outbound.contains(&crate::gip::EXTENDED),
        led: outbound.contains(&10),
        rumble: false,
        wheel_force: false,
        flight_leds: false,
        input_max,
        config_max: 0,
        big_endian: input.is_some_and(|m| m.big_endian),
        audio_range: if layout == Layout::Headset {
            let formats = device.list(1, 2)?;
            if !inbound.contains(&8)
                || !outbound.contains(&8)
                || !inbound.contains(&0x60)
                || formats.is_empty()
                || (formats.as_chunks::<2>().0.iter().any(|f| f[1] != 0)
                    && !outbound.contains(&0x60))
            {
                return Err(Unsupported(
                    "missing advertised headset formats or commands",
                ));
            }
            let start = header + device.offsets[1] + 1;
            Some((start, start + formats.len()))
        } else {
            None
        },
        hid_range: if layout == Layout::Chatpad {
            if !inbound.contains(&0x0b) {
                return Err(Unsupported("missing chatpad HID report command"));
            }
            let hid = device.list(6, 1)?;
            if hid.len() <= 9
                || hid[..2] != [9, 0x21]
                || hid[5..7] != [1, 0x22]
                || usize::from(word(hid, 7).ok_or(Malformed)?) != hid.len() - 9
            {
                return Err(Malformed);
            }
            let start = header + device.offsets[6] + 1;
            Some((start, start + hid.len()))
        } else {
            None
        },
        overflow_max: 0,
        share,
        overflow_share: has(&OVERFLOW_SHARE),
        dli,
    };
    let mut config_request = false;
    let mut force_commands = 0;
    let mut light_commands = 0;
    let mut paddle_report = false;
    let mut paddle_enable = false;
    for m in &contracts.0 {
        let len = m.maximum;
        match m.command {
            0x0c if layout == Layout::Gamepad && m.upstream && len == SPLIT_PADDLE_BYTES => {
                paddle_report = true
            }
            0x4d if m.downstream && len >= 2 => paddle_enable = true,
            0 if layout == Layout::Flight && m.upstream && m.downstream && len >= 4 => {
                config_request = true;
                profile.config_max = len;
            }
            10 if m.downstream => {
                if layout == Layout::Wheel && len >= 3 {
                    profile.rumble = true;
                }
                config_request |= match layout {
                    Layout::Wheel => len >= 3,
                    Layout::Arcade => len >= 1,
                    _ => false,
                }
            }
            1 if layout == Layout::Flight && m.upstream && m.downstream && len >= 6 => {
                light_commands |= 1
            }
            2 if layout == Layout::Flight && m.downstream && len >= 34 => light_commands |= 2,
            11 if layout == Layout::Wheel && m.downstream && len >= 60 => force_commands |= 1,
            12 if layout == Layout::Wheel && m.downstream && len >= 9 => force_commands |= 2,
            13 if layout == Layout::Wheel && m.downstream && len >= 53 => force_commands |= 4,
            0x21 if m.upstream => profile.config_max = len,
            0x26 if m.upstream => profile.overflow_max = len,
            9 if layout == Layout::Arcade && m.downstream && len >= 2 => profile.rumble = true,
            9 if layout == Layout::Gamepad && m.downstream && len >= 9 => profile.rumble = true,
            _ => {}
        }
    }
    profile.flight_leds = light_commands == 3;
    profile.wheel_force = force_commands == 7;
    if layout.configuration().is_some()
        && (!config_request || profile.config_max < if layout == Layout::Wheel { 11 } else { 4 })
    {
        return Err(Unsupported("missing class configuration messages"));
    }
    if profile.overflow_share && profile.overflow_max < SHARE_BYTES {
        return Err(Unsupported("missing or short Share overflow report"));
    }
    if layout == Layout::Gamepad
        && hardware == (0x045e, 0x02e3)
        && profile.input_max == 29
        && !profile.share
        && !profile.dli
    {
        profile.paddles = Some(Paddles::Original);
    }
    if layout == Layout::Gamepad && hardware == (0x045e, 0x0b00) {
        // Elite Series 2 offsets are relative to the GIP payload. Never
        // interpret the function map or DLI timestamp as paddle data.
        let body = profile.input_max.saturating_sub(
            SHARE_BYTES * usize::from(profile.share) + DLI_BYTES * usize::from(profile.dli),
        );
        profile.paddles = match (major, minor) {
            (4, _) if body >= 16 => Some(Paddles::Inline(14)),
            (5, 0..=10) if body >= 20 => Some(Paddles::Inline(18)),
            (5, 11..) if paddle_report && paddle_enable => Some(Paddles::Separate),
            _ => None,
        };
    }
    Ok((profile, contracts))
}

// Published binary example in MS-GIPUSB §2.2.2 (Microsoft, 2024).
#[cfg(test)]
pub const SAMPLE: [u8; 182] = [
    0x10, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb6, 0x00,
    0x77, 0x00, 0x16, 0x00, 0x1b, 0x00, 0x1c, 0x00, 0x23, 0x00, 0x29, 0x00, 0x46, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x06, 0x01, 0x02, 0x03,
    0x04, 0x06, 0x07, 0x05, 0x01, 0x04, 0x05, 0x06, 0x0a, 0x01, 0x1a, 0x00, 0x57, 0x69, 0x6e, 0x64,
    0x6f, 0x77, 0x73, 0x2e, 0x58, 0x62, 0x6f, 0x78, 0x2e, 0x49, 0x6e, 0x70, 0x75, 0x74, 0x2e, 0x47,
    0x61, 0x6d, 0x65, 0x70, 0x61, 0x64, 0x03, 0x56, 0xff, 0x76, 0x97, 0xfd, 0x9b, 0x81, 0x45, 0xad,
    0x45, 0xb6, 0x45, 0xbb, 0xa5, 0x26, 0xd6, 0x2c, 0x40, 0x2e, 0x08, 0xdf, 0x07, 0xe1, 0x45, 0xa5,
    0xab, 0xa3, 0x12, 0x7a, 0xf1, 0x97, 0xb5, 0xe7, 0x1f, 0xf3, 0xb8, 0x86, 0x73, 0xe9, 0x40, 0xa9,
    0xf8, 0x2f, 0x21, 0x26, 0x3a, 0xcf, 0xb7, 0x02, 0x17, 0x00, 0x20, 0x0e, 0x00, 0x01, 0x00, 0x10,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x17,
    0x00, 0x09, 0x09, 0x00, 0x01, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gamepad_emu_validates_message_contracts_and_firmware() {
        let id = (0x1234, 0x5678);
        let emu = |len| {
            example(
                "Windows.Xbox.Input.GamepadEmu",
                &[],
                &[],
                &[(0x20, len, 0x16), (9, 9, 0x0e)],
                (1, 0),
                &[],
            )
        };
        let bytes = emu(16);
        let (profile, first) = parse(&bytes, id, (1, 0)).unwrap();
        assert_eq!(profile.layout, Layout::Gamepad);
        let input = first.upstream(0x20).unwrap();
        assert!(input.sequenced && input.reliable && !input.downstream);
        assert!(first.downstream(9).unwrap().reliable && first.upstream(9).is_none());
        assert_eq!(parse(&emu(18), id, (1, 0)).unwrap().0.input_max, 18);
        assert!(parse(&bytes, id, (1, 1)).is_err());
        assert!(parse(&bytes[..bytes.len() - 1], id, (1, 0)).is_err());
        assert!(parse(&emu(13), id, (1, 0)).is_err());
    }

    #[test]
    fn original_elite_requires_its_own_gamepad_report() {
        let id = (0x045e, 0x02e3);
        let version = (2, 3);
        let parse = |hardware, length| {
            let blob = gamepad_example(version, length, false);
            profile(&blob, hardware, version).unwrap().paddles
        };
        assert_eq!(parse(id, 29), Some(Paddles::Original));
        for length in [14, 28, 30] {
            assert_eq!(parse(id, length), None);
        }
        // Stripping Series 2 extensions must not turn another report into an original Elite.
        for (length, interfaces) in [
            (29, &[DLI][..]),
            (37, &[DLI]),
            (47, &[SHARE]),
            (55, &[SHARE, DLI]),
        ] {
            let blob = example(
                "Windows.Xbox.Input.Gamepad",
                &[],
                &[],
                &[(0x20, length, 0x10)],
                version,
                interfaces,
            );
            assert_eq!(profile(&blob, id, version).unwrap().paddles, None);
        }
        assert_eq!(parse((0x1234, 0x02e3), 29), None);
        assert_eq!(parse((0x045e, 0x02d1), 29), None);
        let nav = class_example(
            "Windows.Xbox.Input.NavigationController",
            &[],
            &[],
            &[(0x20, 29, 0x10)],
        );
        assert_eq!(profile(&nav, id, (1, 0)).unwrap().paddles, None);
    }

    #[test]
    fn elite_paddles_require_matching_hardware_and_report_contracts() {
        let elite = (0x045e, 0x0b00);
        let gamepad = "Windows.Xbox.Input.Gamepad";
        let parse = |id, name, version, length, extra: &[(u8, u16, u8)]| {
            let mut messages = vec![(0x20, length, 0x10)];
            messages.extend_from_slice(extra);
            let blob = example(name, &[], &[], &messages, version, &[SHARE, DLI]);
            profile(&blob, id, version).unwrap().paddles
        };
        let split = [(0x0c, 17, 0x10), (0x4d, 64, 0x1a)];
        for id in [(0x045e, 0x02e3), (0x045e, 0x0b12), (0x1234, 0x0b00)] {
            assert_eq!(parse(id, gamepad, (4, 8), 50, &split), None);
            assert_eq!(parse(id, gamepad, (5, 11), 46, &split), None);
        }
        assert_eq!(
            parse(
                elite,
                "Windows.Xbox.Input.NavigationController",
                (5, 11),
                46,
                &split
            ),
            None
        );
        // A function map or timestamp cannot supply missing vendor bytes.
        assert_eq!(parse(elite, gamepad, (4, 8), 41, &split), None);
        assert_eq!(parse(elite, gamepad, (5, 10), 45, &split), None);
        assert_eq!(
            parse(elite, gamepad, (5, 10), 46, &split),
            Some(Paddles::Inline(18))
        );
        assert_eq!(
            parse(elite, gamepad, (5, 11), 46, &split),
            Some(Paddles::Separate)
        );
        for extra in [
            &[split[0]][..],
            &[split[1]],
            &[(0x0c, 16, 0x10), split[1]],
            &[(0x0c, 17, 8), split[1]],
            &[split[0], (0x4d, 1, 8)],
            &[split[0], (0x4d, 64, 0x10)],
        ] {
            assert_eq!(parse(elite, gamepad, (5, 11), 46, extra), None);
        }
    }

    #[test]
    fn share_reports_must_fit_their_advertised_extensions() {
        let parse = |interfaces: &[[u8; 16]], main, overflow| {
            let blob = example(
                "Windows.Xbox.Input.Gamepad",
                &[],
                &[],
                &[(0x20, main, 0x10), (0x26, overflow, 0x10)],
                (5, 23),
                interfaces,
            );
            profile(&blob, (0x045e, 0x0b12), (5, 23))
        };
        assert!(parse(&[], 14, 0).is_ok());
        for maximum in 14..=24 {
            let p = parse(&[DLI], maximum, 0).unwrap();
            for len in 14..=usize::from(maximum) {
                assert!(p.accepts_main_input(len));
                assert_eq!(p.has_timestamp(len), len >= 22);
            }
        }
        for (interfaces, minimum) in [(&[SHARE][..], 32), (&[SHARE, DLI], 40)] {
            assert!(parse(interfaces, minimum - 1, 0).is_err());
            assert!(parse(interfaces, minimum, 0).unwrap().share);
        }
        for size in [0, 17] {
            assert!(parse(&[OVERFLOW_SHARE], 14, size).is_err());
        }
        assert!(parse(&[OVERFLOW_SHARE], 14, 18).unwrap().overflow_share);
    }

    #[test]
    fn published_metadata_selects_advertised_features() {
        let profile = profile(&SAMPLE, (0, 0), (1, 0)).unwrap();
        assert_eq!(profile.layout, Layout::Gamepad);
        assert_eq!(profile.input_max, 14);
        assert!(profile.guide && profile.led && profile.rumble);
        assert!(!profile.share);
        assert!(super::profile(&SAMPLE, (0, 0), (1, 1)).is_err());
    }

    #[test]
    fn preferred_order_and_report_directions() {
        // Insert two preferred types before Gamepad, adjusting the two offsets
        // that follow the list (interfaces and the message table).
        let with_types = |first: &str, len: u8| {
            let mut blob = SAMPLE.to_vec();
            blob[16 + 0x77 + 1 + 3] = len;
            let classes = 16 + 0x29;
            let mut prefix = Vec::new();
            for name in [first, "Windows.Xbox.Input.NavigationController"] {
                prefix.extend((name.len() as u16).to_le_bytes());
                prefix.extend(name.as_bytes());
            }
            for position in [14, 16, 28] {
                let value = word(&blob, position).unwrap() + prefix.len() as u16;
                blob[position..position + 2].copy_from_slice(&value.to_le_bytes());
            }
            blob[classes] = 3;
            blob.splice(classes + 1..classes + 1, prefix);
            profile(&blob, (0, 0), (1, 0)).unwrap()
        };
        let nav = with_types("Example.Xbox.Device", 14);
        assert_eq!(nav.layout, Layout::Navigation);
        assert!(!nav.rumble);
        // GamepadEmu can only claim a report that fits a standard gamepad.
        let emu = "Windows.Xbox.Input.GamepadEmu";
        assert_eq!(with_types(emu, 14).layout, Layout::Gamepad);
        assert_eq!(with_types(emu, 2).layout, Layout::Navigation);
        let mut blob = SAMPLE;
        let messages = 16 + 0x77 + 1;
        // Mark the rumble command upstream only.
        blob[messages + 23 + 7] = 0x10;
        assert!(!profile(&blob, (0, 0), (1, 0)).unwrap().rumble);
        blob[messages + 7] = 8;
        assert!(profile(&blob, (0, 0), (1, 0)).is_err());
    }

    #[test]
    fn malformed_offsets_and_truncation_are_rejected() {
        for len in 0..SAMPLE.len() {
            assert!(profile(&SAMPLE[..len], (0, 0), (1, 0)).is_err());
        }
        for pos in [0, 14, 16, 18, 26, 28, 16 + 0x29 + 1, 16 + 0x77 + 1] {
            let mut blob = SAMPLE;
            blob[pos..pos + 2].copy_from_slice(&u16::MAX.to_le_bytes());
            assert!(profile(&blob, (0, 0), (1, 0)).is_err(), "offset {pos}");
        }
        let mut blob = SAMPLE;
        blob[16 + 0x29 + 3] = b'?';
        assert_eq!(
            profile(&blob, (0, 0), (1, 0)).unwrap().layout,
            Layout::Unbound
        );
    }
}

// Construct the metadata compiler's seven-section layout for class replay.
#[cfg(test)]
pub fn class_example(name: &str, hid: &[u8], audio: &[u8], messages: &[(u8, u16, u8)]) -> Vec<u8> {
    example(name, hid, audio, messages, (1, 0), &[])
}

#[cfg(test)]
pub fn gamepad_example(version: (u16, u16), length: u16, share: bool) -> Vec<u8> {
    example(
        "Windows.Xbox.Input.Gamepad",
        &[],
        &[],
        &[(0x20, length, 0x10), (9, 9, 8)],
        version,
        if share { &[SHARE] } else { &[] },
    )
}

#[cfg(test)]
pub fn series_example(version: (u16, u16), timestamp: bool) -> Vec<u8> {
    // MS-GIPUSB 3.1.5.6.1.3.2 lists the four interfaces for a Share gamepad.
    // In a GUID on the wire the first three fields are little endian.
    let mut interfaces = vec![
        0x9776ff56_9bfd_4581_ad45_b645bba526d6u128,
        0x082e402c_07df_45e1_a5ab_a3127af197b5,
        0xb8f31fe7_7386_40e9_a9f8_2f21263acfb7,
        0xecddd2fe_d387_4294_bd96_1a712e3dc77d,
    ];
    let length = if timestamp {
        interfaces.push(0x87f2e56b_c3bb_49b1_8265_fffff37799ee);
        44 // Four vendor bytes and an eight-byte timestamp around the function map.
    } else {
        32
    };
    let interfaces: Vec<_> = interfaces
        .into_iter()
        .map(|guid| {
            let mut wire = guid.to_be_bytes();
            wire[..4].reverse();
            wire[4..6].reverse();
            wire[6..8].reverse();
            wire
        })
        .collect();
    example(
        "Windows.Xbox.Input.Gamepad",
        &[],
        &[],
        &[(0x20, length, 0x10), (9, 9, 8)],
        version,
        &interfaces,
    )
}

#[cfg(test)]
pub(crate) fn example(
    name: &str,
    hid: &[u8],
    audio: &[u8],
    messages: &[(u8, u16, u8)],
    version: (u16, u16),
    interfaces: &[[u8; 16]],
) -> Vec<u8> {
    let mut types = (name.len() as u16).to_le_bytes().to_vec();
    types.extend(name.as_bytes());
    let firmware = [version.0.to_le_bytes(), version.1.to_le_bytes()];
    let mut device = vec![0; 22];
    // The One S and Elite 2 recordings advertise extended commands
    // in both directions. Include them even in the v1 gamepad tests
    // so a command list alone cannot select the v2 exchange.
    let command = if name == "Windows.Xbox.Input.Gamepad" {
        0x1e
    } else {
        0x60
    };
    for (index, (count, data)) in [
        (1, firmware.as_flattened()),
        (audio.len() / 2, audio),
        (9, &[1, 2, 3, 4, 6, 7, 8, 11, command]),
        (6, &[1, 4, 5, 6, 8, command]),
        (1, &types),
        (interfaces.len(), interfaces.as_flattened()),
        (hid.len(), hid),
    ]
    .into_iter()
    .enumerate()
    {
        if count == 0 {
            continue;
        }
        let offset = (device.len() as u16).to_le_bytes();
        device[2 + 2 * index..4 + 2 * index].copy_from_slice(&offset);
        device.push(count as u8);
        device.extend(data);
    }
    let size = (device.len() as u16).to_le_bytes();
    device[..2].copy_from_slice(&size);
    device.push(messages.len() as u8);
    for &(command, length, flags) in messages {
        let mut msg = [0; 23];
        msg[0] = 23;
        msg[2] = command;
        msg[3..5].copy_from_slice(&length.to_le_bytes());
        msg[7] = flags;
        device.extend(msg);
    }
    let mut blob = vec![0; 16];
    blob[0] = 16;
    blob[2] = 1;
    blob[14..16].copy_from_slice(&((16 + device.len()) as u16).to_le_bytes());
    blob.extend(device);
    blob
}

#[cfg(test)]
mod accessory_tests {
    use super::*;
    #[test]
    fn accessory_outputs_require_all_advertised_directions_and_lengths() {
        let wheel = |messages: &[(u8, u16, u8)]| {
            let mut base = vec![(32, 17, 16), (33, 11, 16), (10, 3, 8)];
            base.extend_from_slice(messages);
            profile(
                &class_example("Microsoft.Xbox.Input.Wheel", &[], &[], &base),
                (0, 0),
                (1, 0),
            )
            .unwrap()
            .wheel_force
        };
        assert!(wheel(&[(11, 60, 8), (12, 9, 8), (13, 53, 8)]));
        assert!(!wheel(&[(11, 59, 8), (12, 9, 8), (13, 53, 8)]));
        assert!(!wheel(&[(11, 60, 16), (12, 9, 8), (13, 53, 8)]));
        assert!(!wheel(&[(11, 60, 8), (13, 53, 8)]));
        let flight = |length, flags| {
            profile(
                &class_example(
                    "Microsoft.Xbox.Input.FlightStick",
                    &[],
                    &[],
                    &[(32, 43, 16), (0, 4, 32), (1, 6, 32), (2, length, flags)],
                ),
                (0, 0),
                (1, 0),
            )
            .unwrap()
            .flight_leds
        };
        assert!(flight(34, 8));
        assert!(!flight(33, 8));
        assert!(!flight(34, 16));
    }
    #[test]
    fn advertised_classes_and_message_contracts() {
        for (name, layout, max, request, config) in [
            (
                "Microsoft.Xbox.Input.FlightStick",
                Layout::Flight,
                43,
                (0, 4, 0x20),
                (0, 4, 0x20),
            ),
            (
                "Microsoft.Xbox.Input.Wheel",
                Layout::Wheel,
                17,
                (10, 3, 8),
                (33, 11, 16),
            ),
            (
                "Microsoft.Xbox.Input.ArcadeStick",
                Layout::Arcade,
                22,
                (10, 1, 8),
                (33, 4, 16),
            ),
        ] {
            let bytes = class_example(name, &[], &[], &[(32, max, 16), request, config]);
            assert_eq!(profile(&bytes, (0, 0), (1, 0)).unwrap().layout, layout);
            assert!(
                profile(
                    &class_example(name, &[], &[], &[(32, max, 16)]),
                    (0, 0),
                    (1, 0)
                )
                .is_err()
            );
        }
        let desc = [9, 0x21, 0x11, 1, 0, 1, 0x22, 3, 0, 5, 1, 0xc0];
        let chatpad = class_example("Windows.Xbox.Input.Chatpad", &desc, &[], &[]);
        let (a, b) = profile(&chatpad, (0, 0), (1, 0))
            .unwrap()
            .hid_range
            .unwrap();
        assert_eq!(&chatpad[a..b], &desc);
        let mut truncated = chatpad;
        truncated[a + 7] += 1;
        assert!(profile(&truncated, (0, 0), (1, 0)).is_err());
        let headset = class_example("Windows.Xbox.Input.Headset", &[], &[9, 16, 0, 5], &[]);
        let (a, b) = profile(&headset, (0, 0), (1, 0))
            .unwrap()
            .audio_range
            .unwrap();
        assert_eq!(&headset[a..b], &[9, 16, 0, 5]);
    }
}
