mod devices;

use super::{Action, Launch, Tray, View, WifiChange, wifi};
use crate::{
    session::ControllerList,
    status::{self, PairingFeedback, Permission},
};
use ksni::{
    Category, Icon, MenuItem, ToolTip,
    menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu},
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

fn info(label: impl AsRef<str>) -> Item {
    StandardItem {
        label: menu_label(label.as_ref()),
        enabled: false,
        ..Default::default()
    }
    .into()
}

// Tray hosts size the menu to the longest label and may ignore newlines.
// Bound both the width and the number of rows used by driver messages.
fn notice(items: &mut Vec<Item>, radio: Option<&str>, message: &str) {
    if let Some(radio) = radio {
        let label = format!("{radio}  ·  {message}");
        if label.chars().count() <= WIDTH {
            items.push(info(label));
            return;
        }
        items.push(info(radio));
    }
    let mut rest = message.trim();
    for _ in 0..2 {
        let Some((end, next)) = rest.char_indices().nth(WIDTH) else {
            items.push(info(rest));
            return;
        };
        let split = if next.is_whitespace() {
            end
        } else {
            rest[..end].rfind(char::is_whitespace).unwrap_or(end)
        };
        items.push(info(rest[..split].trim_end()));
        rest = rest[split..].trim_start();
    }
    items.push(info(rest));
}

fn submenu(label: String, items: Vec<Item>) -> Item {
    SubMenu {
        label: menu_label(&label),
        submenu: items,
        ..Default::default()
    }
    .into()
}

fn button(label: impl AsRef<str>, action: Action, enabled: bool) -> Item {
    StandardItem {
        label: menu_label(label.as_ref()),
        enabled,
        activate: Box::new(move |tray: &mut Tray| {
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

fn rumble(port: &str, target: Option<&str>, checked: bool, editable: bool) -> Item {
    let state = if checked { "off" } else { "on" };
    let (label, request) = match target {
        Some(id) => ("Controller rumble", format!("rumble {id} {state}")),
        None => ("Global rumble", format!("rumble {state}")),
    };
    checkbox(label, checked, editable, control(port, request))
}

fn checkbox(label: &str, checked: bool, editable: bool, action: Action) -> Item {
    CheckmarkItem {
        label: menu_label(label),
        checked,
        enabled: editable,
        activate: Box::new(move |tray: &mut Tray| {
            if editable {
                let _ = tray.actions.try_send(action.clone());
            }
        }),
        ..Default::default()
    }
    .into()
}

fn wifi_menu(settings: Option<&wifi::Settings>, busy: bool, usb: bool) -> Item {
    use wifi::Preference::{Dedicated, Shared};
    let Some(settings) = settings else {
        return info("Wi-Fi settings unavailable");
    };
    let mut rows = Vec::new();
    if let Some(name) = &settings.card {
        rows.push(checkbox(
            "Enable Wi-Fi mode",
            true,
            !busy,
            Action::Wifi(WifiChange::Off),
        ));
        rows.push(info(format!("Card  ·  {name}")));
        if usb {
            rows.push(info("Standby while a receiver is connected"));
        }
    } else {
        match settings.available.as_slice() {
            [] => rows.push(info("No computer Wi-Fi card detected")),
            [name] => {
                rows.push(checkbox(
                    "Enable Wi-Fi mode",
                    false,
                    !busy,
                    Action::Wifi(WifiChange::On(name.clone())),
                ));
                rows.push(info(format!("Card  ·  {name}")));
            }
            names => rows.push(submenu(
                "Enable Wi-Fi mode on…".into(),
                names
                    .iter()
                    .map(|name| button(name, Action::Wifi(WifiChange::On(name.clone())), !busy))
                    .collect(),
            )),
        }
    }
    if busy {
        rows.push(info("Applying Wi-Fi settings…"));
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
            select: Box::new(move |tray: &mut Tray, index| {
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
            rows.push(info("Works offline and keeps auto-connect enabled"));
            rows.push(info("Sharing a connection may interrupt Wi-Fi"));
        }
        Dedicated => rows.push(info("Uses an idle card and may pause auto-connect")),
    }
    submenu("Wi-Fi".into(), rows)
}

fn diagnostics(view: &View) -> Item {
    let ready = !view.changing_wifi && !view.launching_diagnostics;
    let mut rows = vec![
        button(
            "Live status…",
            Action::Launch(Launch::Status),
            !view.watching,
        ),
        button(
            "Run diagnostics…",
            Action::Launch(Launch::Diagnostics { report_only: false }),
            ready,
        ),
        button(
            "Save read-only report…",
            Action::Launch(Launch::Diagnostics { report_only: true }),
            ready,
        ),
        Item::Separator,
        info(format!("Xax  ·  {}", crate::VERSION)),
    ];
    for adapter in &view.adapters {
        if let Ok(state) = &adapter.state {
            let version = state.driver_version.as_deref().unwrap_or("unknown");
            rows.push(info(format!("Driver {}  ·  {version}", adapter.port)));
            if state
                .driver_version
                .as_deref()
                .is_some_and(status::version_mismatch)
            {
                rows.push(info("Version mismatch"));
            }
        }
    }
    submenu("Diagnostics".into(), rows)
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
        if let Some(seconds) = state.resync_seconds {
            items.push(info(format!(
                "Hold sync again on the same controller ({seconds}s)"
            )));
        } else if let Some(seconds) = state.restart_seconds {
            items.push(info(format!(
                "Restart this controller, hold sync again ({seconds}s)"
            )));
        } else if let Some(feedback) = &state.feedback
            && !state.approvals.iter().any(|a| a.kind == Permission::Device)
        {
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
            notice(&mut items, None, error);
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
                    devices::append(&mut items, port, state, self.view.renaming);
                }
                Err(error) => {
                    notice(&mut items, Some(&radio), &error.reason);
                    if let Some(retry) = error.retry {
                        items.push(info(retry.to_string()));
                    }
                }
            }
        }
        items.push(Item::Separator);
        if let Some((port, enabled)) = global {
            items.push(rumble(port, None, enabled, true));
        }
        let usb = self
            .view
            .adapters
            .iter()
            .any(|a| !a.port.starts_with("wifi:"));
        items.push(wifi_menu(
            self.view.wifi.as_ref(),
            self.view.changing_wifi,
            usb,
        ));
        items.push(diagnostics(&self.view));
        items.push(button("Hide tray icon", Action::Hide, true));
        items
    }
}
