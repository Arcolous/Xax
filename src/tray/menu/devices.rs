use super::{
    Action, Item, Launch, WIDTH, button, checkbox, control, info, notice, rumble, shorten, submenu,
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

fn review(port: &str, prompt: &PendingApproval, read_only: bool) -> Item {
    let (title, allow) = match prompt.kind {
        Permission::Device => ("Review pairing", "Approve device"),
        Permission::Chatpad => ("Review Chatpad", "Allow keyboard input"),
    };
    let mut rows = vec![info(format!(
        "{UNCERTIFIED_DEVICE}  ·  {:04x}:{:04x}",
        prompt.vendor, prompt.product
    ))];
    notice(&mut rows, None, prompt.kind.advice());
    if read_only {
        rows.push(info("For this connection only"));
    }
    rows.push(info(format!("Request  ·  {}", prompt.request)));
    rows.push(Item::Separator);
    // Always answer the exact expiring request, never the reusable slot.
    for (label, action) in [("Deny", "deny"), (allow, "approve")] {
        rows.push(button(
            label,
            control(port, format!("{action} {}", prompt.request)),
            true,
        ));
    }
    submenu(format!("{title}  ·  [{}]", prompt.slot), rows)
}

fn chatpad(port: &str, state: &ControllerList, device: &PairedDevice) -> Option<Item> {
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
    let mut rows = vec![info(UNCERTIFIED_DEVICE)];
    notice(&mut rows, None, Permission::Chatpad.advice());
    if state.read_only {
        rows.push(info("For this connection only"));
    }
    let new = if enabled { "off" } else { "on" };
    rows.push(checkbox(
        "Allow keyboard input",
        enabled,
        true,
        control(port, format!("chatpad {} {new}", crate::hex(&device.id))),
    ));
    Some(submenu("Chatpad".into(), rows))
}

fn headset(audio: &Headset, label: String) -> Item {
    let mut rows = vec![info(&audio.name)];
    if let Some(mutes) = &audio.mutes {
        for (label, field, checked) in [
            ("Mute microphone", "microphone-mute", mutes.microphone),
            ("Mute speakers", "speaker-mute", mutes.speaker),
        ] {
            rows.push(checkbox(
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
            rows.push(info("Read-only controls"));
        } else if mutes.pending {
            rows.push(info("Updating…"));
        }
    } else {
        rows.push(info("Waiting for headset volume…"));
    }
    submenu(label, rows)
}

fn naming(items: &mut Vec<Item>, port: &str, id: Mac, nickname: &Option<String>, busy: bool) {
    items.push(button(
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
            "Clear nickname",
            control(port, format!("rename {} --clear", crate::hex(&id))),
            !busy,
        ));
    }
}

fn unpair(port: &str, id: &str, name: &str) -> Item {
    submenu(
        "Unpair…".into(),
        vec![
            info("You’ll need to pair again to reconnect."),
            button(
                format!("Unpair {name}"),
                control(port, format!("unpair {id}")),
                true,
            ),
        ],
    )
}

fn paired(port: &str, state: &ControllerList, device: &PairedDevice, busy: bool) -> Item {
    let id = crate::hex(&device.id);
    let name = device.nickname.as_ref().unwrap_or(&device.name);
    let label = match device.state {
        PairedState::Connected(slot) => named(&format!("[{slot}] "), name, ""),
        PairedState::Pending => named("", name, &format!("  ·  Pending  ·  {}", &id[8..])),
        PairedState::Offline => named("", name, &format!("  ·  Offline  ·  {}", &id[8..])),
    };
    let mut rows = vec![info(&device.name), info(format!("ID  ·  {id}"))];
    if let Some(item) = chatpad(port, state, device) {
        rows.push(item);
    }
    if !state.read_only {
        rows.push(Item::Separator);
        naming(&mut rows, port, device.id, &device.nickname, busy);
        if !matches!(device.state, PairedState::Connected(_)) {
            rows.push(rumble(port, Some(&id), device.rumble, true));
        }
        rows.push(unpair(port, &id, name));
    }
    submenu(label, rows)
}

fn details(pad: &Controller, channel: Option<u8>) -> Item {
    let mut rows = vec![info(&pad.name)];
    if let Some(dbm) = pad.signal_dbm {
        rows.push(info(format!("Signal  ·  ~{dbm} dBm")));
    }
    if let Some(channel) = channel {
        rows.push(info(format!("Channel  ·  {channel}")));
    }
    if let Some(rates) = &pad.rates {
        rows.push(info(format!(
            "Input {} Hz  ·  Wake {} Hz",
            rates.input_hz, rates.wake_hz
        )));
    }
    if let Some(version) = &pad.firmware {
        rows.push(info(format!("Firmware  ·  {version}")));
    }
    if let Some(profile) = pad.profile {
        rows.push(info(match profile {
            0 => "Profile  ·  Default".into(),
            n => format!("Profile  ·  {n}"),
        }));
    }
    for accessory in &pad.accessories {
        rows.push(info(format!("Accessory  ·  {accessory}")));
    }
    submenu("Details".into(), rows)
}

fn controller(port: &str, state: &ControllerList, pad: &Controller, busy: bool) -> Item {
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
    if let Some(enabled) = pad.rumble {
        items.push(rumble(port, Some(&id), enabled, !state.read_only));
        if !state.global_rumble {
            items.push(info("Global rumble is off"));
        }
    }
    if pad.layout == Layout::Gamepad {
        let can_rumble = state.global_rumble && pad.rumble == Some(true);
        if pad.led || pad.rumble.is_some() {
            items.push(button(
                "Identify",
                control(port, format!("identify {id}")),
                !pad.checking && (pad.led || can_rumble),
            ));
        }
        if pad.rumble.is_some() {
            items.push(button(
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
        items.push(headset(audio, title));
    }
    if let Some(saved) = &state.paired
        && let Some(device) = saved.iter().find(|d| d.id == pad.id)
        && let Some(item) = chatpad(port, state, device)
    {
        items.push(item);
    }
    items.push(details(pad, state.channel));
    if !state.read_only {
        naming(&mut items, port, pad.id, &pad.nickname, busy);
    }
    if pad.layout == Layout::Gamepad || !state.read_only {
        items.push(Item::Separator);
    }
    if pad.layout == Layout::Gamepad {
        items.push(button(
            "Turn off controller",
            control(port, format!("power-off {id}")),
            !pad.checking,
        ));
    }
    if !state.read_only {
        items.push(unpair(port, &id, name));
    }
    submenu(label, items)
}

pub(super) fn append(items: &mut Vec<Item>, port: &str, state: &ControllerList, renaming: bool) {
    for prompt in &state.approvals {
        items.push(review(port, prompt, state.read_only));
    }
    let mut connected: Vec<_> = state
        .controllers
        .iter()
        .map(|pad| controller(port, state, pad, renaming))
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
                audio,
                format!("[{}] {}", audio.slot, nickname.unwrap_or(&audio.name)),
            ));
        }
    }
    if connected.len() > 4 {
        items.push(submenu("Connected devices".into(), connected));
    } else {
        items.extend(connected);
    }
    if let Some(devices) = &state.paired {
        if devices.is_empty() {
            items.push(info("No paired devices"));
        } else {
            const GROUP: usize = 12;
            let entries = |devices: &[PairedDevice]| {
                devices
                    .iter()
                    .map(|d| paired(port, state, d, renaming))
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
                            format!("Devices {}–{}", start + 1, start + page.len()),
                            entries(page),
                        )
                    })
                    .collect()
            };
            items.push(submenu("Paired devices".into(), rows));
        }
    }
}
