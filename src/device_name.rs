// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use crate::metadata::Layout;
use std::process::Command;

fn known(vendor: u16, product: u16) -> Option<(Layout, &'static str)> {
    use Layout::*;
    // These VID/PID pairs give display names. Advertised GIP metadata selects the handler.
    Some(match (vendor, product) {
        (0x045e, 0x02d1 | 0x02dd) => (Gamepad, "Xbox One Wireless Controller"),
        (0x045e, 0x02ea) => (Gamepad, "Xbox One S Wireless Controller"),
        (0x045e, 0x02e3) => (Gamepad, "Xbox Elite Wireless Controller"),
        (0x045e, 0x0b00) => (Gamepad, "Xbox Elite Wireless Controller Series 2"),
        (0x045e, 0x0b0a) => (Gamepad, "Xbox Adaptive Controller"),
        (0x045e, 0x0b12) => (Gamepad, "Xbox Wireless Controller (Series X|S)"),
        (0x045e, 0x02f3) => (Chatpad, "Xbox One Chatpad"),
        (0x045e, 0x0111) => (Headset, "Xbox One Chat Headset"),
        (0x045e, 0x02f6) => (Headset, "Xbox Controller Headset"),
        (0x045e, 0x0b17) => (Headset, "Xbox Wireless Headset"),
        (0x1532, 0x0a16) => (Headset, "Razer Thresher"),
        (0x1532, 0x0a25 | 0x0a27) => (Headset, "Razer Kaira Pro"),
        (0x2f12, 0x0023) => (Headset, "LucidSound LS35X"),
        _ => return None,
    })
}

pub fn class(layout: Layout) -> &'static str {
    match layout {
        Layout::Gamepad => "Gamepad",
        Layout::Chatpad => "Chatpad",
        Layout::Headset => "Headset",
        Layout::Wheel => "Racing wheel",
        Layout::Flight => "Flight stick",
        Layout::Arcade => "Arcade stick",
        Layout::Navigation => "Navigation controller",
        Layout::Unbound => "GIP device",
    }
}

pub fn hello(vendor: u16, product: u16, primary: bool) -> String {
    if primary && let Some((_, name)) = known(vendor, product) {
        return name.into();
    }
    format!("GIP device ({vendor:04x}:{product:04x})")
}

pub fn resolve(
    layout: Layout,
    vendor: u16,
    product: u16,
    primary: bool,
    parent_ids: Option<(u16, u16)>,
) -> String {
    let model = match known(vendor, product) {
        _ if parent_ids == Some((vendor, product)) => None,
        Some((expected, name)) => (expected == layout).then(|| name.to_owned()),
        None if primary || parent_ids.is_some() => database_model(vendor, product),
        None => None,
    };
    model.unwrap_or_else(|| format!("{} ({vendor:04x}:{product:04x})", class(layout)))
}

// Query the local database only when metadata is accepted, never per report.
fn database_model(vendor: u16, product: u16) -> Option<String> {
    let alias = format!("usb:v{vendor:04X}p{product:04X}*");
    let result = Command::new("systemd-hwdb")
        .args(["query", &alias])
        .output()
        .or_else(|e| {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e);
            }
            Command::new("udevadm")
                .args(["hwdb", &format!("--test={alias}")])
                .output()
        })
        .ok()?;
    if !result.status.success() {
        return None;
    }
    let output = std::str::from_utf8(&result.stdout).ok()?;
    let model = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("ID_MODEL_FROM_DATABASE="))?
        .trim();
    (!model.is_empty() && !model.chars().any(char::is_control)).then(|| model.to_owned())
}

// Keep the full model on byte-limited Linux devices whenever possible.
// Even an unusually long hardware database name leaves room for one character.
pub fn display(model: &str, nickname: Option<&str>, limit: usize) -> String {
    let budget = limit.saturating_sub(" - ".len());
    let Some(nickname) = nickname.filter(|n| {
        !n.is_empty() && n.ceil_char_boundary(1) + model.ceil_char_boundary(1) <= budget
    }) else {
        return model[..model.floor_char_boundary(limit)].to_owned();
    };
    let model = &model[..model.floor_char_boundary(budget - nickname.ceil_char_boundary(1))];
    let end = nickname.floor_char_boundary(budget - model.len());
    format!("{} - {model}", nickname[..end].trim_end())
}

// Match the slot prefix in xax status, even when the nickname is unset.
pub fn linux_name(slot: u8, model: &str, nickname: Option<&str>, limit: usize) -> String {
    let mut name = format!("[{slot}] ");
    name.truncate(limit);
    name.push_str(&display(model, nickname, limit - name.len()));
    name
}

pub fn label(slot: u8, index: u8, name: &str) -> String {
    if name.is_empty() {
        return format!("Slot {slot}.{index}");
    }
    format!("Slot {slot}.{index} · {name}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use Layout::*;

    #[test]
    fn linux_names_distinguish_slots_and_reserve_space_for_the_model() {
        let model = "Xbox One Wireless Controller";
        assert_eq!(
            linux_name(1, model, None, 127),
            "[1] Xbox One Wireless Controller"
        );
        assert_eq!(
            linux_name(2, model, None, 127),
            "[2] Xbox One Wireless Controller"
        );
        let long = "🎮".repeat(16);
        let input = linux_name(16, model, Some(&long), 78);
        assert_eq!(input, format!("[16] {} - {model}", "🎮".repeat(10)));
        assert_eq!(
            linux_name(16, model, Some(&long), 127),
            format!("[16] {long} - {model}")
        );
    }

    #[test]
    fn names_preserve_the_model_and_truncate_on_utf8_boundaries() {
        let model = "Xbox One Wireless Controller";
        assert_eq!(display(model, None, 78), model);
        assert_eq!(
            display(model, Some("Main"), 78),
            "Main - Xbox One Wireless Controller"
        );
        assert_eq!(display(model, Some("Main"), 0), "");
        assert_eq!(display(model, Some("🎮"), 4), "Xbox");
        let long = "🎮".repeat(16);
        let input = display(model, Some(&long), 78);
        assert!(input.len() <= 78 && input.ends_with(" - Xbox One Wireless Controller"));
        assert_eq!(
            display(model, Some(&long), 127),
            format!("{long} - {model}")
        );
        let huge = display(&"é".repeat(80), Some(&long), 78);
        assert!(huge.len() <= 78 && huge.starts_with("🎮 - é"));
    }

    #[test]
    fn matches_model_and_layout_and_keeps_shared_expansion_ids_generic() {
        for (layout, vendor, product, parent, expected) in [
            (
                Gamepad,
                0x045e,
                0x02d1,
                None,
                "Xbox One Wireless Controller",
            ),
            (
                Gamepad,
                0x045e,
                0x0b12,
                None,
                "Xbox Wireless Controller (Series X|S)",
            ),
            (
                Chatpad,
                0x045e,
                0x02f3,
                Some((0x045e, 0x02d1)),
                "Xbox One Chatpad",
            ),
            (
                Headset,
                0x045e,
                0x02f6,
                Some((0x045e, 0x0b12)),
                "Xbox Controller Headset",
            ),
            (Headset, 0x1532, 0x0a27, None, "Razer Kaira Pro"),
            (Headset, 0x2f12, 0x0023, None, "LucidSound LS35X"),
            (Headset, 0x045e, 0x02d1, None, "Headset (045e:02d1)"),
            (
                Headset,
                0x0e6f,
                0x0139,
                Some((0x0e6f, 0x0139)),
                "Headset (0e6f:0139)",
            ),
            (
                Gamepad,
                0x045e,
                0x02d1,
                Some((0x045e, 0x02d1)),
                "Gamepad (045e:02d1)",
            ),
        ] {
            assert_eq!(
                resolve(layout, vendor, product, parent.is_none(), parent),
                expected
            );
        }
        assert_eq!(hello(0x045e, 0x02d1, false), "GIP device (045e:02d1)");
        assert_eq!(
            resolve(Gamepad, 0x1234, 0x02d1, false, None),
            "Gamepad (1234:02d1)"
        );
    }

    #[test]
    #[ignore = "requires a populated local udev USB hardware database"]
    fn linux_database_names() {
        for (layout, vendor, product, model) in [
            (Gamepad, 0x0e6f, 0x0139, "Afterglow"),
            (Arcade, 0x1532, 0x0a00, "Atrox"),
        ] {
            assert!(resolve(layout, vendor, product, true, None).contains(model));
        }
    }
}
