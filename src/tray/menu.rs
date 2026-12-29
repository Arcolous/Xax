// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

mod devices;
mod icons;

use super::{Action, Launch, Tray, View, WifiChange, wifi};
use crate::{
    session::ControllerList,
    status::{self, PairingFeedback, Permission},
};
pub(super) use icons::Icons;
use ksni::{
    Category, Icon, MenuItem, ToolTip,
    menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, Submenu},
};
use std::sync::atomic::Ordering;

type Item = MenuItem<Tray>;

const WIDTH: usize = 48;

// A menu expands to fit its longest row. Reserve space for meaningful
// suffixes (charge, state, etc.) before clipping a user or hardware name.
fn shorten(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut line = String::new();
    let mut used = 0;
    for c in text.chars() {
        let cost = if c == '_' { 2 } else { 1 };
        if used + cost > width {
            if used == width {
                line.pop();
            }
            line.push('…');
            break;
        }
        used += cost;
        line.push(if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            ' '
        } else {
            c
        });
    }
    line
}

fn menu_label(text: &str) -> String {
    shorten(text, WIDTH).replace('_', "__")
}

fn info(icon: &[u8], label: impl AsRef<str>) -> Item {
    StandardItem {
        label: menu_label(label.as_ref()),
        icon_data: icon.to_vec(),
        enabled: false,
        ..Default::default()
    }
    .into()
}

// Tray hosts size the menu to the longest label and may ignore newlines.
// Bound both the width and the number of rows used by driver messages.
fn notice(items: &mut Vec<Item>, mut icon: &[u8], radio: Option<(&[u8], &str)>, message: &str) {
    if let Some((adapter, radio)) = radio {
        let label = format!("{radio}  ·  {message}");
        if label.chars().count() <= WIDTH {
            items.push(info(icon, label));
            return;
        }
        items.push(info(adapter, radio));
    }
    let mut rest = message.trim();
    for _ in 0..2 {
        let Some((end, next)) = rest.char_indices().nth(WIDTH) else {
            items.push(info(icon, rest));
            return;
        };
        let split = if next.is_whitespace() {
            end
        } else {
            rest[..end].rfind(char::is_whitespace).unwrap_or(end)
        };
        items.push(info(icon, rest[..split].trim_end()));
        icon = &[]; // Continuation lines belong to the same notice.
        rest = rest[split..].trim_start();
    }
    items.push(info(icon, rest));
}

fn submenu(icon: &[u8], label: impl AsRef<str>, items: Vec<Item>) -> Item {
    Submenu {
        label: menu_label(label.as_ref()),
        icon_data: icon.to_vec(),
        submenu: items,
        ..Default::default()
    }
    .into()
}

fn button(icon: &[u8], label: impl AsRef<str>, action: Action, enabled: bool) -> Item {
    StandardItem {
        label: menu_label(label.as_ref()),
        icon_data: icon.to_vec(),
        enabled,
        activate: Box::new(move |tray: &mut Tray, _| {
            if enabled {
                let _ = tray.actions.try_send(action.clone());
            }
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

fn rumble(icons: &Icons, port: &str, target: Option<&str>, checked: bool, editable: bool) -> Item {
    let state = if checked { "off" } else { "on" };
    let (label, request) = match target {
        Some(id) => ("Controller rumble", format!("rumble {id} {state}")),
        None => ("Global rumble", format!("rumble {state}")),
    };
    checkbox(
        &icons.rumble,
        label,
        checked,
        editable,
        control(port, request),
    )
}

fn checkbox(icon: &[u8], label: &str, checked: bool, editable: bool, action: Action) -> Item {
    CheckmarkItem {
        label: menu_label(label),
        icon_data: icon.to_vec(),
        checked,
        enabled: editable,
        activate: Box::new(move |tray: &mut Tray, _| {
            if editable {
                let _ = tray.actions.try_send(action.clone());
            }
        }),
        ..Default::default()
    }
    .into()
}

fn wifi_menu(icons: &Icons, settings: Option<&wifi::Settings>, busy: bool, usb: bool) -> Item {
    use wifi::Preference::{Dedicated, Shared};
    let Some(settings) = settings else {
        return info(&icons.wifi, "Wi-Fi settings unavailable");
    };
    let mut rows = Vec::new();
    if let Some(name) = &settings.card {
        rows.push(checkbox(
            &icons.wifi,
            "Enable Wi-Fi mode",
            true,
            !busy,
            Action::Wifi(WifiChange::Off),
        ));
        rows.push(info(&icons.card, format!("Card  ·  {name}")));
        if usb {
            rows.push(info(&icons.info, "Standby while a receiver is connected"));
        }
    } else {
        match settings.available.as_slice() {
            [] => rows.push(info(&icons.card, "No computer Wi-Fi card detected")),
            [name] => {
                rows.push(checkbox(
                    &icons.wifi,
                    "Enable Wi-Fi mode",
                    false,
                    !busy,
                    Action::Wifi(WifiChange::On(name.clone())),
                ));
                rows.push(info(&icons.card, format!("Card  ·  {name}")));
            }
            names => rows.push(submenu(
                &icons.wifi,
                "Enable Wi-Fi mode on…",
                names
                    .iter()
                    .map(|name| {
                        button(
                            &icons.card,
                            name,
                            Action::Wifi(WifiChange::On(name.clone())),
                            !busy,
                        )
                    })
                    .collect(),
            )),
        }
    }
    if busy {
        rows.push(info(&icons.info, "Applying Wi-Fi settings…"));
    }
    rows.push(Item::Separator);
    let selected = usize::from(settings.mode == Dedicated);
    rows.push(
        RadioGroup {
            selected,
            options: ["Shared", "Dedicated"]
                .into_iter()
                .map(|label| RadioItem {
                    label: menu_label(label),
                    enabled: !busy,
                    ..Default::default()
                })
                .collect(),
            select: Box::new(move |tray: &mut Tray, index, _| {
                if !busy && index != selected {
                    let mode = if index == 0 { Shared } else { Dedicated };
                    let _ = tray.actions.try_send(Action::Wifi(WifiChange::Mode(mode)));
                }
            }),
        }
        .into(),
    );
    match settings.mode {
        Shared => {
            rows.push(info(
                &icons.info,
                "On Ethernet, play can pause Wi-Fi auto-connect",
            ));
            rows.push(info(
                &icons.warning,
                "Sharing a connection may interrupt Wi-Fi",
            ));
        }
        Dedicated => rows.push(info(
            &icons.info,
            "Uses an idle card and may pause auto-connect",
        )),
    }
    submenu(&icons.wifi, "Wi-Fi", rows)
}

fn diagnostics(icons: &Icons, view: &View) -> Item {
    let ready = !view.changing_wifi && !view.launching_diagnostics;
    let mut rows = vec![
        button(
            &icons.live,
            "Live status…",
            Action::Launch(Launch::Status),
            !view.watching,
        ),
        button(
            &icons.diagnostics,
            "Run diagnostics…",
            Action::Launch(Launch::Diagnostics { report_only: false }),
            ready,
        ),
        button(
            &icons.save,
            "Save read-only report…",
            Action::Launch(Launch::Diagnostics { report_only: true }),
            ready,
        ),
        Item::Separator,
        info(&icons.xax, format!("Xax  ·  {}", crate::VERSION)),
    ];
    for adapter in &view.adapters {
        if let Ok(state) = &adapter.state {
            let version = state.driver_version.as_deref().unwrap_or("unknown");
            rows.push(info(
                &icons.chip,
                format!("Driver {}  ·  {version}", adapter.port),
            ));
            if state
                .driver_version
                .as_deref()
                .is_some_and(status::version_mismatch)
            {
                rows.push(info(&icons.warning, "Version mismatch"));
            }
        }
    }
    submenu(&icons.diagnostics, "Diagnostics", rows)
}

fn pairing(icons: &Icons, port: &str, state: &ControllerList, items: &mut Vec<Item>) {
    if state.read_only {
        items.push(info(&icons.info, "Read-only session"));
    } else if state.pairing_seconds > 0 {
        items.push(button(
            &icons.stop,
            format!("Stop pairing  ·  {}s left", state.pairing_seconds),
            control(port, "pair --stop"),
            true,
        ));
        items.push(info(&icons.info, "Hold the controller’s pairing button"));
    } else if matches!(
        state.feedback,
        Some(PairingFeedback::Verifying | PairingFeedback::AwaitingApproval)
    ) {
        items.push(button(
            &icons.stop,
            "Cancel pairing",
            control(port, "pair --stop"),
            true,
        ));
        if let Some(seconds) = state.resync_seconds {
            items.push(info(
                &icons.info,
                format!("Hold sync again on the same controller ({seconds}s)"),
            ));
        } else if let Some(seconds) = state.restart_seconds {
            items.push(info(
                &icons.info,
                format!("Restart this controller, hold sync again ({seconds}s)"),
            ));
        } else if let Some(feedback) = &state.feedback
            && !state.approvals.iter().any(|a| a.kind == Permission::Device)
        {
            items.push(info(&icons.info, feedback.to_string()));
        }
    } else {
        items.push(button(
            &icons.pair,
            "Start pairing",
            control(port, "pair"),
            true,
        ));
        if let Some(
            result
            @ (PairingFeedback::Failed | PairingFeedback::Denied | PairingFeedback::TimedOut),
        ) = &state.feedback
        {
            items.push(info(&icons.warning, result.to_string()));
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
        if self.led_on {
            self.icons.lit.clone()
        } else {
            self.icons.unlit.clone()
        }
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

    fn tray_available(&self) {
        self.online.store(true, Ordering::Relaxed);
    }

    fn tray_unavailable(&self, _: ksni::Error) -> bool {
        self.online.store(false, Ordering::Relaxed);
        true
    }

    fn menu(&self) -> Vec<Item> {
        let icons = &self.menu_icons;
        let mut items = vec![info(
            &icons.xax,
            format!("Xax  ·  {}", self.tool_tip().description),
        )];
        if let Some(error) = &self.view.error {
            notice(&mut items, &icons.warning, None, error);
        }
        let mut global = None;
        for adapter in &self.view.adapters {
            let port = &adapter.port;
            items.push(Item::Separator);
            let (symbol, radio) = match port.strip_prefix("wifi:") {
                Some(name) => (&icons.wifi, format!("Wi-Fi  ·  {name}")),
                None => (&icons.usb, format!("USB  ·  {port}")),
            };
            match &adapter.state {
                Ok(state) => {
                    global.get_or_insert((port, state.global_rumble));
                    items.push(info(symbol, radio));
                    pairing(icons, port, state, &mut items);
                    devices::append(icons, &mut items, port, state, self.view.renaming);
                }
                Err(error) => {
                    notice(
                        &mut items,
                        &icons.warning,
                        Some((symbol, &radio)),
                        &error.reason,
                    );
                    if let Some(retry) = error.retry {
                        items.push(info(&icons.info, retry.to_string()));
                    }
                }
            }
        }
        items.push(Item::Separator);
        if let Some((port, enabled)) = global {
            items.push(rumble(icons, port, None, enabled, true));
        }
        let usb = self
            .view
            .adapters
            .iter()
            .any(|a| !a.port.starts_with("wifi:"));
        items.push(wifi_menu(
            icons,
            self.view.wifi.as_ref(),
            self.view.changing_wifi,
            usb,
        ));
        items.push(diagnostics(icons, &self.view));
        items.push(button(&icons.hide, "Hide tray icon", Action::Hide, true));
        items
    }
}
