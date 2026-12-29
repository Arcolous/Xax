// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::{
    Action, Icons, Item, Launch, WIDTH, button, checkbox, control, info, notice, rumble, shorten,
    submenu,
};
use crate::{
    metadata::Layout,
    session::{Controller, ControllerList, Headset, PairedDevice, PairedState, PendingApproval},
    status::{Permission, UNCERTIFIED_DEVICE},
    wire::Mac,
};

fn named(prefix: &str, name: &str, suffix: &str) -> String {
    let budget = WIDTH.saturating_sub(prefix.chars().count() + suffix.chars().count());
    format!("{prefix}{}{suffix}", shorten(name, budget))
}

fn review(icons: &Icons, port: &str, prompt: &PendingApproval, read_only: bool) -> Item {
    let (title, allow) = match prompt.kind {
        Permission::Device => ("Review pairing", "Approve device"),
        Permission::Chatpad => ("Review Chatpad", "Allow keyboard input"),
    };
    let mut rows = vec![info(
        &icons.warning,
        format!(
            "{UNCERTIFIED_DEVICE}  ·  {:04x}:{:04x}",
            prompt.vendor, prompt.product
        ),
    )];
    notice(&mut rows, &icons.info, None, prompt.kind.advice());
    if read_only {
        rows.push(info(&icons.info, "For this connection only"));
    }
    rows.push(info(
        &icons.number,
        format!("Request  ·  {}", prompt.request),
    ));
    rows.push(Item::Separator);
    // Always answer the exact expiring request, never the reusable slot.
    for (icon, label, action) in [
        (&icons.deny, "Deny", "deny"),
        (&icons.approve, allow, "approve"),
    ] {
        rows.push(button(
            icon,
            label,
            control(port, format!("{action} {}", prompt.request)),
            true,
        ));
    }
    submenu(
        &icons.warning,
        format!("{title}  ·  [{}]", prompt.slot),
        rows,
    )
}

fn keep_awake(
    icons: &Icons,
    port: &str,
    state: &ControllerList,
    device: &PairedDevice,
) -> Option<Item> {
    let enabled = device.accessory_keep_awake?;
    let new = if enabled { "off" } else { "on" };
    Some(checkbox(
        &icons.accessory,
        "Awake during accessory use",
        enabled,
        !state.read_only,
        control(port, format!("keep-awake {} {new}", crate::hex(&device.id))),
    ))
}

fn chatpad(
    icons: &Icons,
    port: &str,
    state: &ControllerList,
    device: &PairedDevice,
) -> Option<Item> {
    let enabled = device.chatpad?;
    match device.state {
        PairedState::Connected(slot) => {
            if state
                .approvals
                .iter()
                .any(|a| a.slot == slot && a.kind == Permission::Chatpad)
            {
                return None;
            }
        }
        PairedState::Pending => return None,
        PairedState::Offline if state.read_only => return None,
        PairedState::Offline => {}
    }
    let mut rows = vec![info(&icons.warning, UNCERTIFIED_DEVICE)];
    notice(&mut rows, &icons.info, None, Permission::Chatpad.advice());
    if state.read_only {
        rows.push(info(&icons.info, "For this connection only"));
    }
    let new = if enabled { "off" } else { "on" };
    rows.push(checkbox(
        &icons.keyboard,
        "Allow keyboard input",
        enabled,
        true,
        control(port, format!("chatpad {} {new}", crate::hex(&device.id))),
    ));
    Some(submenu(&icons.keyboard, "Chatpad", rows))
}

fn headset(icons: &Icons, audio: &Headset, label: String) -> Item {
    let mut rows = vec![info(&icons.headset, &audio.name)];
    if let Some(mutes) = &audio.mutes {
        for (icon, label, field, checked) in [
            (
                &icons.mic,
                "Mute microphone",
                "microphone-mute",
                mutes.microphone,
            ),
            (
                &icons.volume,
                "Mute speakers",
                "speaker-mute",
                mutes.speaker,
            ),
        ] {
            rows.push(checkbox(
                icon,
                label,
                checked,
                mutes.writable && !mutes.pending,
                Action::Accessory {
                    id: audio.control_id.clone(),
                    request: format!("mixer {field} {} {}", u8::from(!checked), mutes.instance),
                },
            ));
        }
        if !mutes.writable {
            rows.push(info(&icons.info, "Read-only controls"));
        } else if mutes.pending {
            rows.push(info(&icons.info, "Updating…"));
        }
    } else {
        rows.push(info(&icons.info, "Waiting for headset volume…"));
    }
    submenu(&icons.headset, label, rows)
}

fn naming(
    icons: &Icons,
    items: &mut Vec<Item>,
    port: &str,
    id: Mac,
    nickname: &Option<String>,
    busy: bool,
) {
    items.push(button(
        &icons.rename,
        "Rename…",
        Action::Launch(Launch::Rename {
            port: port.to_owned(),
            id,
            nickname: nickname.clone(),
        }),
        !busy,
    ));
    if nickname.is_some() {
        items.push(button(
            &icons.clear,
            "Clear nickname",
            control(port, format!("rename {} --clear", crate::hex(&id))),
            !busy,
        ));
    }
}

fn unpair(icons: &Icons, port: &str, id: &str, name: &str) -> Item {
    submenu(
        &icons.unpair,
        "Unpair…",
        vec![
            info(&icons.warning, "You’ll need to pair again to reconnect."),
            button(
                &icons.unpair,
                format!("Unpair {name}"),
                control(port, format!("unpair {id}")),
                true,
            ),
        ],
    )
}

// Saved devices and accessory details can have only a model name. Never
// use a nickname to pick the artwork.
fn accessory_icon<'a>(icons: &'a Icons, model: &str) -> Option<&'a [u8]> {
    if model.contains("Headset") {
        Some(&icons.headset)
    } else if model.contains("Chatpad") {
        Some(&icons.keyboard)
    } else {
        None
    }
}

fn paired(
    icons: &Icons,
    port: &str,
    state: &ControllerList,
    device: &PairedDevice,
    busy: bool,
) -> Item {
    let id = crate::hex(&device.id);
    let name = device.nickname.as_ref().unwrap_or(&device.name);
    let label = match device.state {
        PairedState::Connected(slot) => named(&format!("[{slot}] "), name, ""),
        PairedState::Pending => named("", name, &format!("  ·  Pending  ·  {}", &id[8..])),
        PairedState::Offline => named("", name, &format!("  ·  Offline  ·  {}", &id[8..])),
    };
    let icon = match device.state {
        PairedState::Connected(slot)
            if state
                .headsets
                .iter()
                .any(|h| h.slot == slot && h.index == 0) =>
        {
            &icons.headset
        }
        _ => accessory_icon(icons, &device.name).unwrap_or(&icons.pad),
    };
    let mut rows = vec![
        info(icon, &device.name),
        info(&icons.number, format!("ID  ·  {id}")),
    ];
    if !state.read_only && !matches!(device.state, PairedState::Connected(_)) {
        rows.push(rumble(icons, port, Some(&id), device.rumble, true));
    }
    rows.extend(keep_awake(icons, port, state, device));
    rows.extend(chatpad(icons, port, state, device));
    if !state.read_only {
        rows.push(Item::Separator);
        naming(icons, &mut rows, port, device.id, &device.nickname, busy);
        rows.push(unpair(icons, port, &id, name));
    }
    submenu(icon, label, rows)
}

fn details(icons: &Icons, pad: &Controller, channel: Option<u8>) -> Item {
    let mut rows = vec![info(&icons.pad, &pad.name)];
    if let Some(dbm) = pad.signal_dbm {
        rows.push(info(&icons.signal, format!("Signal  ·  ~{dbm} dBm")));
    }
    if let Some(channel) = channel {
        rows.push(info(&icons.number, format!("Channel  ·  {channel}")));
    }
    if let Some(rates) = &pad.rates {
        rows.push(info(
            &icons.waveform,
            format!("Input {} Hz  ·  Wake {} Hz", rates.input_hz, rates.wake_hz),
        ));
    }
    if let Some(version) = &pad.firmware {
        rows.push(info(&icons.chip, format!("Firmware  ·  {version}")));
    }
    if let Some(profile) = pad.profile {
        rows.push(info(
            &icons.profile,
            match profile {
                0 => "Profile  ·  Default".into(),
                n => format!("Profile  ·  {n}"),
            },
        ));
    }
    for accessory in &pad.accessories {
        let icon = accessory_icon(icons, accessory).unwrap_or(&icons.accessory);
        rows.push(info(icon, format!("Accessory  ·  {accessory}")));
    }
    submenu(&icons.info, "Details", rows)
}

fn controller(
    icons: &Icons,
    port: &str,
    state: &ControllerList,
    pad: &Controller,
    busy: bool,
) -> Item {
    let id = crate::hex(&pad.id);
    let name = pad.nickname.as_ref().unwrap_or(&pad.name);
    let mut suffix = String::new();
    if let Some(battery) = &pad.battery {
        suffix.push_str(&format!("  ·  ~{}%", battery.percent));
        if battery.charging == Some(true) || battery.charge_error {
            suffix.push_str(&format!(" ({})", battery.charge()));
        }
    }
    if pad.checking {
        suffix.push_str("  ·  Checking…");
    } else if pad.rumble == Some(false) {
        suffix.push_str("  ·  Rumble off");
    }
    let label = named(&format!("[{}] ", pad.slot), name, &suffix);
    let mut items = Vec::new();
    let saved = state
        .paired
        .as_ref()
        .and_then(|devices| devices.iter().find(|d| d.id == pad.id));
    if let Some(enabled) = pad.rumble {
        items.push(rumble(icons, port, Some(&id), enabled, !state.read_only));
    }
    if let Some(device) = saved {
        items.extend(keep_awake(icons, port, state, device));
    }
    if pad.rumble.is_some() && !state.global_rumble {
        items.push(info(&icons.info, "Global rumble is off"));
    }
    if pad.layout == Layout::Gamepad {
        let can_rumble = state.global_rumble && pad.rumble == Some(true);
        if pad.led || pad.rumble.is_some() {
            items.push(button(
                &icons.identify,
                "Identify",
                control(port, format!("identify {id}")),
                !pad.checking && (pad.led || can_rumble),
            ));
        }
        if pad.rumble.is_some() {
            items.push(button(
                &icons.waveform,
                "Test rumble",
                control(port, format!("test-rumble {id}")),
                !pad.checking && can_rumble,
            ));
        }
    }
    let headsets = state.headsets.iter().filter(|audio| audio.slot == pad.slot);
    let multiple = headsets.clone().nth(1).is_some();
    for audio in headsets {
        let title = if multiple {
            format!("Headset {}  ·  {}", audio.index, audio.name)
        } else {
            "Headset".into()
        };
        items.push(headset(icons, audio, title));
    }
    if let Some(device) = saved {
        items.extend(chatpad(icons, port, state, device));
    }
    items.push(details(icons, pad, state.channel));
    if !state.read_only {
        naming(icons, &mut items, port, pad.id, &pad.nickname, busy);
    }
    if pad.layout == Layout::Gamepad || !state.read_only {
        items.push(Item::Separator);
    }
    if pad.layout == Layout::Gamepad {
        items.push(button(
            &icons.power,
            "Turn off controller",
            control(port, format!("power-off {id}")),
            !pad.checking,
        ));
    }
    if !state.read_only {
        items.push(unpair(icons, port, &id, name));
    }
    submenu(&icons.pad, label, items)
}

pub(super) fn append(
    icons: &Icons,
    items: &mut Vec<Item>,
    port: &str,
    state: &ControllerList,
    renaming: bool,
) {
    for prompt in &state.approvals {
        items.push(review(icons, port, prompt, state.read_only));
    }
    let mut connected: Vec<_> = state
        .controllers
        .iter()
        .map(|pad| controller(icons, port, state, pad, renaming))
        .collect();
    for audio in &state.headsets {
        if !state.controllers.iter().any(|pad| pad.slot == audio.slot) {
            let nickname = state.paired.as_ref().and_then(|saved| {
                saved
                    .iter()
                    .find(|d| d.state == PairedState::Connected(audio.slot))
                    .and_then(|d| d.nickname.as_deref())
            });
            connected.push(headset(
                icons,
                audio,
                format!("[{}] {}", audio.slot, nickname.unwrap_or(&audio.name)),
            ));
        }
    }
    if connected.len() > 4 {
        items.push(submenu(&icons.pad, "Connected devices", connected));
    } else {
        items.extend(connected);
    }
    if let Some(devices) = &state.paired {
        if devices.is_empty() {
            items.push(info(&icons.paired, "No paired devices"));
        } else {
            const GROUP: usize = 12;
            let entries = |devices: &[PairedDevice]| {
                devices
                    .iter()
                    .map(|d| paired(icons, port, state, d, renaming))
                    .collect()
            };
            let rows = if devices.len() <= GROUP {
                entries(devices)
            } else {
                devices
                    .chunks(GROUP)
                    .enumerate()
                    .map(|(index, page)| {
                        let start = index * GROUP;
                        submenu(
                            &icons.paired,
                            format!("Devices {}–{}", start + 1, start + page.len()),
                            entries(page),
                        )
                    })
                    .collect()
            };
            items.push(submenu(&icons.paired, "Paired devices", rows));
        }
    }
}
