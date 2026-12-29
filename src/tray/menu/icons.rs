// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! DBusMenu takes a single PNG per row, unlike the panel's ARGB pixmaps.
//! Keep one set for the current appearance across menu rebuilds and LED flashes.
use crate::tray::Theme;
use zeno::{Cap, Command, Fill, Join, Mask, PathBuilder, Stroke, Style, Transform};

// A 24-unit drawing grid at twice the usual 16px desktop menu size.
const SIZE: u32 = 32;

pub struct Icons {
    pub xax: Vec<u8>,
    pub usb: Vec<u8>,
    pub pair: Vec<u8>,
    pub stop: Vec<u8>,
    pub pad: Vec<u8>,
    pub paired: Vec<u8>,
    pub rumble: Vec<u8>,
    pub wifi: Vec<u8>,
    pub diagnostics: Vec<u8>,
    pub hide: Vec<u8>,
    pub identify: Vec<u8>,
    pub waveform: Vec<u8>,
    pub headset: Vec<u8>,
    pub info: Vec<u8>,
    pub rename: Vec<u8>,
    pub clear: Vec<u8>,
    pub power: Vec<u8>,
    pub unpair: Vec<u8>,
    pub mic: Vec<u8>,
    pub volume: Vec<u8>,
    pub signal: Vec<u8>,
    pub number: Vec<u8>,
    pub chip: Vec<u8>,
    pub live: Vec<u8>,
    pub save: Vec<u8>,
    pub card: Vec<u8>,
    pub warning: Vec<u8>,
    pub keyboard: Vec<u8>,
    pub approve: Vec<u8>,
    pub deny: Vec<u8>,
    pub profile: Vec<u8>,
    pub accessory: Vec<u8>,
}

impl Icons {
    pub fn new(theme: Theme) -> Self {
        let (ink, green) = match theme {
            Theme::Light => (0x232629, 0x209e43),
            Theme::Dark => (0xeff0f1, 0x51e682),
            // No appearance preference or portal. Stay visible on either background.
            Theme::Default => (0x7b8187, 0x24b849),
        };
        let stroke = |width| *Stroke::new(width).cap(Cap::Round).join(Join::Round);
        let line = |path| render(path, stroke(1.8), &[], ink);
        let dotted = |path, dots: &[[f32; 3]]| render(path, stroke(1.8), dots, ink);
        Self {
            // The pixel X from assets/xax.svg, centered in the icon square.
            xax: render(
                "M3 3h4.5v3h3v3h3V6h3V3H21v4.5h-3v3h-3v3h3v3h3V21h-4.5v-3h-3v-3h-3v3h-3v3H3v-4.5h3v-3h3v-3H6v-3H3Z",
                Fill::NonZero,
                &[],
                green,
            ),
            usb: line(
                "M12 18V3m-2 2 2-3 2 3m-2 10-5-3V9m5 3 5-3V7M10 20a2 2 0 1 0 4 0a2 2 0 1 0-4 0ZM5.8 8a1.2 1.2 0 1 0 2.4 0a1.2 1.2 0 1 0-2.4 0ZM15.8 4.5h2.4v2.4h-2.4Z",
            ),
            pair: dotted(
                "M7.8 7.8a6 6 0 0 0 0 8.4m8.4-8.4a6 6 0 0 1 0 8.4M5 5a10 10 0 0 0 0 14M19 5a10 10 0 0 1 0 14",
                &[[12., 12., 2.2]],
            ),
            stop: line("M7 5h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2Z"),
            pad: dotted(
                "M8.5 5.2c2 .5 5 .5 7 0 3.4-.8 4.9 1 5.5 4.1l1.4 7.1c.7 3.8-2.2 5-4.7 2.3L15.4 16H8.6l-2.3 2.7c-2.5 2.7-5.4 1.5-4.7-2.3L3 9.3c.6-3.1 2.1-4.9 5.5-4.1ZM5.5 10.6h4.6M7.8 8.3v4.6",
                &[[15.1, 11.8, 1.23], [17.9, 9., 1.23]],
            ),
            paired: line(
                "M9.5 14.5l5-5m-4.9-1.2L14 4a4.25 4.25 0 1 1 6 6l-4.3 4.4M14.4 15.7 10 20a4.25 4.25 0 1 1-6-6l4.3-4.4",
            ),
            rumble: line(
                "M10 5h4a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2h-4a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2ZM5.2 7a11 11 0 0 0 0 10M2.7 4.5a16 16 0 0 0 0 15M18.8 7a11 11 0 0 1 0 10m2.5-12.5a16 16 0 0 1 0 15",
            ),
            wifi: dotted(
                "M1.8 8.4a16.7 16.7 0 0 1 20.4 0M5 12.2a11.7 11.7 0 0 1 14 0m-10.7 3.6a6.8 6.8 0 0 1 7.4 0",
                &[[12., 19.2, 1.5]],
            ),
            diagnostics: line("M1.5 12h5L10 3l4.5 18 3.2-9h4.8"),
            hide: line(
                "M3 3l18 18M9.4 5.5a10 10 0 0 1 2.6-.3c6.3 0 10.2 6.8 10.2 6.8a17 17 0 0 1-3.3 4.1m-3.1 2.1a11.2 11.2 0 0 1-3.8.6C5.7 18.8 1.8 12 1.8 12a17 17 0 0 1 4.4-5M9.8 9.8a3.1 3.1 0 0 0 4.4 4.4",
            ),
            identify: line(
                "M4.2 12a7.8 7.8 0 1 0 15.6 0a7.8 7.8 0 1 0-15.6 0ZM9.6 12a2.4 2.4 0 1 0 4.8 0a2.4 2.4 0 1 0-4.8 0ZM12 1v4m0 14v4M1 12h4m14 0h4",
            ),
            waveform: line("M2 10v4m4-8v12m4-15v18m4-13v8m4-11v14m4-9v4"),
            headset: line(
                "M3 14v-3a9 9 0 0 1 18 0v3M20 17v1a3.5 3.5 0 0 1-3.5 3.5H13M3 11h3q1.5 0 1.5 1.5v4Q7.5 18 6 18H4.5Q3 18 3 16.5ZM21 11h-3q-1.5 0-1.5 1.5v4q0 1.5 1.5 1.5h1.5Q21 18 21 16.5Z",
            ),
            info: dotted(
                "M2.5 12a9.5 9.5 0 1 0 19 0a9.5 9.5 0 1 0-19 0ZM11 11h1.3v5m-1.6 0h3.2",
                &[[12., 7.6, 1.2]],
            ),
            rename: line("M3 21l1-5L16.5 3.5a2.8 2.8 0 0 1 4 4L8 20l-5 1Zm11.5-15.5 4 4"),
            clear: line("M4 10a8.5 8.5 0 1 1 2 8M4 4v6h6"),
            power: render(
                "M12 2.2v9M6.4 5.9a8.8 8.8 0 1 0 11.2 0",
                stroke(2.),
                &[],
                ink,
            ),
            unpair: line(
                "M11 7l3.1-3.1a4.25 4.25 0 0 1 6 6L17 13m-4 4-3.1 3.1a4.25 4.25 0 0 1-6-6L7 11m0-5V3M3 7h3m11 11v3m4-4h-3",
            ),
            mic: line(
                "M8.5 5.5a3.5 3.5 0 0 1 7 0v6a3.5 3.5 0 0 1-7 0ZM5 10v1.5a7 7 0 0 0 14 0V10m-7 8.5V22",
            ),
            volume: line("M3 9h4l5-4v14l-5-4H3Zm13 0a4.6 4.6 0 0 1 0 6m3-9.5a9.1 9.1 0 0 1 0 13"),
            signal: render("M4 19v-3m5.3 3v-7m5.4 7V8m5.3 11V4", stroke(2.6), &[], ink),
            number: line("M8 3 5 21M18 3l-3 18M3 9h18M2 15h18"),
            chip: line(
                "M7 5h10q2 0 2 2v10q0 2-2 2H7q-2 0-2-2V7q0-2 2-2ZM9 9h6v6H9ZM9 2v3m6-3v3m-6 14v3m6-3v3M2 9h3m-3 6h3m14-6h3m-3 6h3",
            ),
            live: line(
                "M4 3.5h16q2 0 2 2v10q0 2-2 2H4q-2 0-2-2v-10q0-2 2-2ZM8 21h8m-4-3.5V21m-6-9.8h2.7l2-4.2 2.8 7 1.6-2.8H18",
            ),
            save: line("M12 2v13m-5-5 5 5 5-5M3 15v4a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-4"),
            card: line(
                "M4 5h16q2 0 2 2v9q0 2-2 2H4q-2 0-2-2V7q0-2 2-2ZM5 21h10M6 9h5m-5 4h2m7-4h3v4h-3Z",
            ),
            warning: line(
                "M10.3 4a2 2 0 0 1 3.4 0l8.4 14.3a1.8 1.8 0 0 1-1.6 2.7h-17a1.8 1.8 0 0 1-1.6-2.7ZM12 9v4m0 3.7v.2",
            ),
            keyboard: line(
                "M4 5h16q2 0 2 2v10q0 2-2 2H4q-2 0-2-2V7q0-2 2-2ZM6 9h.2M10 9h.2M14 9h.2M18 9h.2M6 12h.2M10 12h.2M14 12h.2M18 12h.2M8 15.5h8",
            ),
            approve: line("M4.5 12l5 5L20 6.5"),
            deny: line("M5.5 5.5l13 13m0-13-13 13"),
            profile: line(
                "M3 7h5m5 0h8M3 17h9m5 0h4M8 7a2.5 2.5 0 1 0 5 0a2.5 2.5 0 1 0-5 0ZM12 17a2.5 2.5 0 1 0 5 0a2.5 2.5 0 1 0-5 0Z",
            ),
            accessory: line("M9 2v6m6-6v6M5 8h14M7 8v4a5 5 0 0 0 10 0V8m-5 9v5"),
        }
    }
}

fn render(path: &str, style: impl Into<Style<'static>>, dots: &[[f32; 3]], color: u32) -> Vec<u8> {
    debug_assert!(zeno::validate_svg(path).is_ok(), "{path}");
    let mut shape = Vec::<Command>::new();
    zeno::apply(path, style, None, &mut shape);
    for &[x, y, radius] in dots {
        shape.add_circle([x, y], radius);
    }
    let scale = SIZE as f32 / 24.;
    let (alpha, _) = Mask::new(&shape)
        .size(SIZE, SIZE)
        .transform(Some(Transform::scale(scale, scale)))
        .render();
    let [_, r, g, b] = color.to_be_bytes();
    let rgba: Vec<u8> = alpha.into_iter().flat_map(|a| [r, g, b, a]).collect();
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, SIZE, SIZE);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_filter(png::Filter::NoFilter);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&rgba))
        .expect("encode a fixed-size menu icon in memory");
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn pixels(bytes: &[u8]) -> Vec<u8> {
        let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
        let mut rgba = vec![0; (SIZE * SIZE * 4) as usize];
        let frame = reader.next_frame(&mut rgba).unwrap();
        assert_eq!((frame.width, frame.height), (SIZE, SIZE));
        assert_eq!(frame.color_type, png::ColorType::Rgba);
        assert_eq!(frame.bit_depth, png::BitDepth::Eight);
        rgba
    }

    #[test]
    fn menu_artwork_keeps_its_shape_across_appearances() {
        let light = Icons::new(Theme::Light);
        let dark = Icons::new(Theme::Dark);
        let default = Icons::new(Theme::Default);
        for (a, b, c) in [
            (light.xax, dark.xax, default.xax),
            (light.pad, dark.pad, default.pad),
            (light.rumble, dark.rumble, default.rumble),
        ] {
            let [a, b, c] = [a, b, c].map(|data| pixels(&data));
            assert_ne!(a, b);
            assert_ne!(a, c);
            assert_ne!(b, c);
            let alpha = |rgba: &[u8]| rgba.iter().skip(3).step_by(4).copied().collect::<Vec<_>>();
            let mask = alpha(&a);
            assert!(mask.contains(&0) && mask.contains(&255));
            assert_eq!(mask, alpha(&b));
            assert_eq!(mask, alpha(&c));
        }
    }
}
