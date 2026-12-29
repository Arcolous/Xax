// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Orbit. Render the same vector artwork on each tray pixel grid. The badge
//! is part of the pixmap, so panels need no separate overlay support.
use ksni::Icon;
use zeno::{Command, Fill, Mask, PathBuilder, PathData, Stroke, Transform};

const SHELL: &str = "M1.1 21.2C1.7 15.6 3.1 8.2 5.8 6Q8.4 3.9 12.4 5.35Q16 6.5 19.6 5.35Q23.6 3.9 26.2 6C28.9 8.2 30.3 15.6 30.9 21.2C31.5 26.6 27.2 28.2 24.2 25L20.1 20.9H11.9L7.8 25C4.8 28.2 .5 26.6 1.1 21.2Z";

// Numerals on a 7 × 10 grid, with one unit of spacing. Keep the same weight
// and alignment on desktops with different fonts and text settings.
const DIGITS: [&str; 10] = [
    "M3.5 0C1.1 0 0 1.8 0 5C0 8.2 1.1 10 3.5 10C5.9 10 7 8.2 7 5C7 1.8 5.9 0 3.5 0ZM3.5 2C4.5 2 4.8 3.1 4.8 5C4.8 6.9 4.5 8 3.5 8C2.5 8 2.2 6.9 2.2 5C2.2 3.1 2.5 2 3.5 2Z",
    "M.3 2.1 3.1.1H5V8H6.8V9.9H.5V8H2.7V2.9L1.3 3.8Z",
    "M0 2.6Q.8 0 3.6 0C5.7 0 6.9 1.2 6.9 3 6.9 4.5 6 5.5 4.4 6.8L3.2 7.9H7V9.9H.1V8L3.5 5C4.4 4.2 4.7 3.7 4.7 3.1 4.7 2.3 4.2 2 3.5 2 2.7 2 2.2 2.6 1.9 3.3Z",
    "M.15 1.6Q1.3 0 3.7 0C5.6 0 6.7 1 6.7 2.6Q6.7 4 5.25 4.75Q7 5.2 7 7C7 8.9 5.5 10 3.45 10Q1.05 10 0 8.25L1.6 7Q2.4 8.1 3.5 8.1Q4.8 8.1 4.8 6.95Q4.8 5.85 3.1 5.85H2.15V4H3.2Q4.5 4 4.5 2.95Q4.5 1.95 3.4 1.95Q2.45 1.95 1.7 2.9Z",
    "M3.85.15H6V6H7V7.9H6V9.85H3.9V7.9H0V5.95ZM3.95 3.2 2.1 6H3.95Z",
    "M.65.15H6.6V2.1H2.6L2.45 3.95Q3.15 3.55 4 3.55C5.9 3.55 7 4.8 7 6.65C7 8.5 5.65 10 3.4 10Q1.2 10 0 8.4L1.45 7.05Q2.3 8.05 3.45 8.05Q4.8 8.05 4.8 6.7Q4.8 5.4 3.4 5.4Q2.6 5.4 1.95 6L.32 5.55Z",
    "M6.55 1.25 5.2 2.75Q4.5 1.95 3.7 1.95Q2.3 1.95 2.15 4.3Q2.95 3.55 4.2 3.55C6 3.55 7 4.8 7 6.65C7 8.5 5.6 10 3.6 10C1.25 10 0 8.35 0 5.25C0 2.15 1.2 0 3.8 0Q5.55 0 6.55 1.25ZM3.6 5.35A1.38 1.38 0 1 0 3.6 8.11A1.38 1.38 0 1 0 3.6 5.35Z",
    "M0 .15H7V1.95L3.3 9.85H.85L4.65 2.2H0Z",
    "M3.5 0C1.55 0 .3 1 .3 2.7Q.3 4 1.7 4.85Q0 5.55 0 7.15C0 8.9 1.45 10 3.5 10C5.55 10 7 8.9 7 7.15Q7 5.55 5.3 4.85Q6.7 4 6.7 2.7C6.7 1 5.45 0 3.5 0ZM3.5 1.8A1.15 1.15 0 1 0 3.5 4.1A1.15 1.15 0 1 0 3.5 1.8ZM3.5 5.85A1.35 1.17 0 1 0 3.5 8.19A1.35 1.17 0 1 0 3.5 5.85Z",
    "M.4 8.65 1.85 7.15Q2.5 8.05 3.45 8.05Q4.9 8.05 4.95 5.65Q4.2 6.4 2.95 6.4C1.15 6.4 0 5.2 0 3.35C0 1.5 1.4 0 3.45 0C5.9 0 7 1.75 7 4.8C7 7.85 5.75 10 3.3 10Q1.45 10 .4 8.65ZM3.45 1.9A1.38 1.38 0 1 0 3.45 4.66A1.38 1.38 0 1 0 3.45 1.9Z",
];

pub(super) struct Pixmaps {
    pub lit: Vec<Icon>,
    pub unlit: Vec<Icon>,
}

pub(super) fn pixmaps(count: usize, light: bool) -> Pixmaps {
    let digits = count.min(999).to_string();
    let (lit, unlit) = [16, 20, 22, 24, 28, 32, 40, 48, 64]
        .into_iter()
        .map(|size| render(size, &digits, light))
        .unzip();
    Pixmaps { lit, unlit }
}

fn render(size: i32, digits: &str, light: bool) -> (Icon, Icon) {
    let mut icon = Icon {
        width: size,
        height: size,
        data: vec![0; (4 * size * size) as usize],
    };
    let (shell, shadow, controls, green) = if light {
        (0x253349, 0x121b2e, 0xedf2f9, 0x26d575)
    } else {
        (0xf0f6ff, 0xa2b6d0, 0x222b3d, 0x53f594)
    };

    // A contrasting edge also separates the shell from a panel whose
    // color differs from the desktop's application color scheme.
    let scale = size as f32 / 32.;
    paint(
        &mut icon,
        Mask::new(SHELL).style(Stroke::new(1.6)),
        Some(controls),
    );
    paint(
        &mut icon,
        Mask::new(SHELL).render_offset([0., 1.15 * scale]),
        Some(shadow),
    );
    paint(&mut icon, &mut Mask::new(SHELL), Some(shell));

    let mut buttons = Vec::<Command>::new();
    buttons
        .add_round_rect([5., 11.925], 8.2, 2.45, 1.225, 1.225)
        .add_round_rect([7.875, 9.05], 2.45, 8.2, 1.225, 1.225)
        .add_circle([19.7, 12.35], 1.4)
        .add_circle([22.55, 9.25], 1.4)
        .add_circle([25.4, 12.15], 1.4);
    paint(&mut icon, &mut Mask::new(&buttons), Some(controls));

    // Grow the circle into a pill toward the left for larger groups. Cut
    // out the gap so the panel itself shows through, including on glass.
    let (center, width) = match digits.len() {
        1 => (23.5, 16.),
        2 => (21., 20.),
        _ => (17.5, 27.),
    };
    let left = center - width / 2.;
    let mut badge = Vec::<Command>::new();
    badge.add_round_rect([left - 1.15, 13.85], width + 2.3, 18.3, 9.15, 9.15);
    paint(&mut icon, &mut Mask::new(&badge), None);
    badge.clear();
    badge.add_round_rect([left, 15.], width, 16., 8., 8.);
    paint(&mut icon, &mut Mask::new(&badge), Some(green));

    // Fit the numeral strokes to whole pixels. At 16 px each digit gets
    // three columns and a full pixel separates adjacent digits.
    let gap = scale.round().max(1.);
    let pitch = (8. * scale)
        .round()
        .min(((width - 3.) * scale + gap) / digits.len() as f32);
    let height = (10.3 * scale).round();
    let start = (center * scale - (digits.len() as f32 * pitch - gap) / 2.).round();
    let top = (23. * scale - height / 2.).round();
    let glyph = Transform::scale((pitch - gap) / (7. * scale), height / (10. * scale));
    let mut label = Vec::<Command>::new();
    for (i, digit) in digits.bytes().enumerate() {
        let x = start + i as f32 * pitch;
        zeno::apply(
            DIGITS[(digit - b'0') as usize],
            Fill::EvenOdd,
            Some(glyph.then_translate(x / scale, top / scale)),
            &mut label,
        );
    }
    paint(
        &mut icon,
        Mask::new(&label).style(Fill::EvenOdd),
        Some(0x092b23),
    );

    // Keep the dark rim visible on both shells. Only the center changes
    // between frames, so flashing never redraws the controller or badge.
    let mut led = Vec::<Command>::new();
    led.add_circle([16., 10.], 2.6);
    paint(&mut icon, &mut Mask::new(&led), Some(0x092b23));
    let unlit = icon.clone();
    led.clear();
    led.add_circle([16., 10.], 1.85);
    paint(&mut icon, &mut Mask::new(&led), Some(green));
    (icon, unlit)
}

// ksni expects straight-alpha ARGB in network byte order. Composite the
// covered portion of each pixel, or erase it for the transparent gap.
fn paint(icon: &mut Icon, mask: &mut Mask<impl PathData>, color: Option<u32>) {
    let size = icon.width as u32;
    let scale = size as f32 / 32.;
    let (coverage, _) = mask
        .size(size, size)
        .transform(Some(Transform::scale(scale, scale)))
        .render();
    let (pixels, _) = icon.data.as_chunks_mut::<4>();
    for (pixel, alpha) in pixels.iter_mut().zip(coverage) {
        if alpha == 0 {
            continue;
        }
        let covered = u32::from(alpha);
        let behind = (255 - covered) * u32::from(pixel[0]);
        let Some(rgb) = color else {
            pixel[0] = ((behind + 127) / 255) as u8;
            continue;
        };
        let front = covered * 255;
        let total = front + behind;
        pixel[0] = ((total + 127) / 255) as u8;
        for (channel, source) in pixel[1..].iter_mut().zip(&rgb.to_be_bytes()[1..]) {
            *channel = ((u32::from(*channel) * behind + u32::from(*source) * front + total / 2)
                / total) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_counts_at_every_size_in_both_themes() {
        use std::collections::HashSet;

        for path in [SHELL].into_iter().chain(DIGITS) {
            zeno::validate_svg(path).unwrap();
        }
        for light in [false, true] {
            let mut seen = HashSet::new();
            for n in (0..=16).chain([32, 99, 100, 999]) {
                for icon in pixmaps(n, light).lit {
                    let size = icon.width;
                    let (pixels, remainder) = icon.data.as_chunks::<4>();
                    assert!(remainder.is_empty());
                    assert_eq!(pixels.len(), (size * size) as usize);
                    assert!(pixels[..size as usize].iter().all(|p| p[0] == 0));
                    assert!(pixels.iter().any(|p| (1..255).contains(&p[0])));
                    assert!(seen.insert(icon.data), "duplicate at {size}px, count {n}");
                }
            }
        }
    }

    #[test]
    fn flashing_only_changes_the_light_at_every_size() {
        for light in [false, true] {
            let frames = pixmaps(999, light);
            for (on, off) in frames.lit.iter().zip(&frames.unlit) {
                let size = on.width as usize;
                let center = (size * 10 / 32 * size + size / 2) * 4;
                assert!(on.data[center + 2] > off.data[center + 2], "{size}px");
                let below = (size * 12).div_ceil(32) * size * 4;
                assert_eq!(on.data[below..], off.data[below..], "{size}px");
            }
        }
    }

    #[test]
    fn orbit_eight_has_two_open_counters() {
        let (icon, _) = render(64, "8", false);
        let pixel = |y: usize| {
            let at = (y * 64 + 47) * 4;
            &icon.data[at..at + 4]
        };
        let green = [255, 0x53, 0xf5, 0x94];
        assert_eq!(pixel(42), green);
        assert_eq!(pixel(46), [255, 0x09, 0x2b, 0x23]);
        assert_eq!(pixel(50), green);
    }
}
