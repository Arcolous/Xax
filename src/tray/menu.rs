use super::{Action, Tray};
use crate::{
    metadata::Layout,
    session::{Controller, ControllerList},
    status::PairingFeedback,
};
use ksni::{
    Category, Icon, MenuItem, ToolTip,
    menu::{CheckmarkItem, StandardItem, SubMenu},
};
use std::sync::atomic::Ordering;

type Item = MenuItem<Tray>;

fn info(label: impl Into<String>) -> Item {
    StandardItem {
        label: label.into().replace('_', "__"),
        enabled: false,
        ..Default::default()
    }
    .into()
}

fn submenu(label: String, items: Vec<Item>) -> Item {
    SubMenu {
        label: label.replace('_', "__"),
        submenu: items,
        ..Default::default()
    }
    .into()
}

fn button(label: impl Into<String>, action: Action, enabled: bool) -> Item {
    StandardItem {
        label: label.into().replace('_', "__"),
        enabled,
        activate: Box::new(move |tray: &mut Tray| {
            let _ = tray.actions.try_send(action.clone());
        }),
        ..Default::default()
    }
    .into()
}

fn control(port: &str, request: impl Into<String>) -> Action {
    Action::Control {
        port: port.to_owned(),
        request: request.into(),
    }
}

fn rumble(port: &str, target: Option<&str>, checked: bool, editable: bool) -> Item {
    let state = if checked { "off" } else { "on" };
    let (label, request) = match target {
        Some(id) => ("Controller rumble", format!("rumble {id} {state}")),
        None => ("Global rumble", format!("rumble {state}")),
    };
    let action = control(port, request);
    CheckmarkItem {
        label: label.into(),
        checked,
        enabled: editable,
        activate: Box::new(move |tray: &mut Tray| {
            let _ = tray.actions.try_send(action.clone());
        }),
        ..Default::default()
    }
    .into()
}

fn details(pad: &Controller) -> Item {
    let mut rows = vec![info(&pad.name)];
    if let Some(dbm) = pad.signal_dbm {
        rows.push(info(format!("Signal  ·  ~{dbm} dBm")));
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

fn controller(port: &str, state: &ControllerList, pad: &Controller) -> Item {
    let id = crate::hex(&pad.id);
    let name = pad.nickname.as_ref().unwrap_or(&pad.name);
    let mut label = format!("[{}] {name}", pad.slot);
    if let Some(battery) = &pad.battery {
        label.push_str(&format!("  ·  ~{}%", battery.percent));
        if battery.charging == Some(true) || battery.charge_error {
            label.push_str(&format!(" ({})", battery.charge()));
        }
    }
    if pad.checking {
        label.push_str("  ·  Checking…");
    } else if pad.rumble == Some(false) {
        label.push_str("  ·  Rumble off");
    }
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
    items.push(details(pad));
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
        items.push(submenu(
            "Unpair…".into(),
            vec![
                info("You’ll need to pair again to reconnect."),
                button(
                    format!("Unpair {name}"),
                    control(port, format!("unpair {id}")),
                    true,
                ),
            ],
        ));
    }
    submenu(label, items)
}

fn pairing(port: &str, state: &ControllerList, items: &mut Vec<Item>) {
    if state.read_only {
        items.push(info("Read-only session"));
    } else if state.pairing_seconds > 0 {
        items.push(button(
            format!("Stop pairing  ·  {}s left", state.pairing_seconds),
            control(port, "pair --stop"),
            true,
        ));
        items.push(info("Hold the controller’s pairing button"));
    } else if matches!(
        state.feedback,
        Some(PairingFeedback::Verifying | PairingFeedback::AwaitingApproval)
    ) {
        items.push(button("Cancel pairing", control(port, "pair --stop"), true));
        if let Some(seconds) = state.restart_seconds {
            items.push(info(format!(
                "Restart the controller and hold sync again ({seconds}s)"
            )));
        } else if let Some(feedback) = &state.feedback {
            items.push(info(feedback.to_string()));
        }
    } else {
        items.push(button("Start pairing", control(port, "pair"), true));
        if let Some(
            result
            @ (PairingFeedback::Failed | PairingFeedback::Denied | PairingFeedback::TimedOut),
        ) = &state.feedback
        {
            items.push(info(result.to_string()));
        }
    }
}

impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "xax".into()
    }

    fn title(&self) -> String {
        "Xax".into()
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        let description = match self.view.count() {
            0 if self.view.adapters.is_empty() && self.view.error.is_some() => {
                "Status unavailable".into()
            }
            0 if self.view.adapters.is_empty() => "No adapter detected".into(),
            1 => "1 controller connected".into(),
            count => format!("{count} controllers connected"),
        };
        ToolTip {
            title: self.title(),
            description,
            ..Default::default()
        }
    }

    fn watcher_online(&self) {
        self.online.store(true, Ordering::Relaxed);
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        self.online.store(false, Ordering::Relaxed);
        true
    }

    fn menu(&self) -> Vec<Item> {
        let mut items = vec![info(format!("Xax  ·  {}", self.tool_tip().description))];
        if let Some(error) = &self.view.error {
            items.push(info(error));
        }
        let mut global = None;
        for adapter in &self.view.adapters {
            let port = &adapter.port;
            items.push(Item::Separator);
            let radio = match port.strip_prefix("wifi:") {
                Some(name) => format!("Wi-Fi  ·  {name}"),
                None => format!("USB  ·  {port}"),
            };
            match &adapter.state {
                Ok(state) => {
                    global.get_or_insert((port, state.global_rumble));
                    items.push(info(radio));
                    pairing(port, state, &mut items);
                    for pad in &state.controllers {
                        items.push(controller(port, state, pad));
                    }
                }
                Err(error) => items.push(info(format!("{radio}  ·  {error}"))),
            }
        }
        items.push(Item::Separator);
        if let Some((port, enabled)) = global {
            items.push(rumble(port, None, enabled, true));
        }
        items.push(button("Hide tray icon", Action::Hide, true));
        items
    }
}
