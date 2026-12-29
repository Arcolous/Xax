// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! The tray runs as the logged-in user, separately from every radio session.
mod icon;
mod launch;
mod menu;

use crate::{
    control_socket,
    session::{ControllerList, wifi},
    status::{self, Retry, WifiState},
    usb,
};
use futures_lite::StreamExt;
use ksni::TrayMethods;
use launch::Launch;
use nix::unistd::Uid;
use std::{
    env, fs, io,
    os::{
        linux::net::SocketAddrExt,
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixDatagram},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    time::{Duration, Instant},
};
use zbus::{Connection, OwnedVariant, Proxy};

const HELP: &str = "Usage: xax tray [show|hide|status]

Run the tray icon in the foreground. It starts automatically at desktop login.
  show     Enable the icon and start it in this desktop session
  hide     Hide the icon now and at future logins
  status   Show your saved preference";

fn preference() -> io::Result<PathBuf> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
        .ok_or_else(|| io::Error::other("no user configuration directory"))?;
    Ok(config.join("xax/tray-hidden"))
}

fn hide(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    match fs::File::create_new(path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

pub fn command(args: &[String]) -> io::Result<()> {
    if matches!(args, [arg] if matches!(arg.as_str(), "--help" | "-h")) {
        println!("{HELP}");
        return Ok(());
    }
    if Uid::effective().is_root() {
        return Err(io::Error::other("run xax tray as your desktop user"));
    }
    if let [arg, port, id] = args
        && arg == "--rename"
    {
        return launch::prompt_name(port, id);
    }
    let path = preference()?;
    match args {
        [] => run(&path),
        [arg] if arg == "hide" => {
            hide(&path)?;
            println!("Tray icon hidden. Run xax tray show to restore it.");
            Ok(())
        }
        [arg] if arg == "show" => {
            if let Err(e) = fs::remove_file(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
            if env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
                Command::new(env::current_exe()?)
                    .arg("tray")
                    .process_group(0)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()?;
            }
            println!("Tray icon enabled.");
            Ok(())
        }
        [arg] if arg == "status" => {
            let state = if path.try_exists()? {
                "hidden"
            } else {
                "enabled"
            };
            println!("Tray icon {state}.");
            Ok(())
        }
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, HELP)),
    }
}

#[derive(PartialEq, Eq)]
struct Adapter {
    port: String,
    state: Result<ControllerList, Unavailable>,
}

#[derive(PartialEq, Eq)]
struct Unavailable {
    reason: String,
    retry: Option<Retry>,
}

fn unavailable(port: &str, error: io::Error) -> Unavailable {
    let reason = match error.kind() {
        io::ErrorKind::ConnectionRefused if wifi::port(port) => match status::read(port) {
            Ok(s) => match s.wifi_service {
                Some(WifiState::Failed { reason, retry }) => {
                    return Unavailable {
                        reason,
                        retry: Some(retry),
                    };
                }
                Some(state) => state.to_string(),
                None => "Controls unavailable".into(),
            },
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => "Driver offline".into(),
            Err(e) => e.to_string(),
        },
        io::ErrorKind::ConnectionRefused => "Driver offline".into(),
        _ => error.to_string(),
    };
    Unavailable {
        reason,
        retry: None,
    }
}

fn scan() -> io::Result<Vec<Adapter>> {
    let adapters = usb::adapters()?;
    let wifi = wifi::automatic_port(&adapters)?;
    let mut result = Vec::new();
    for port in wifi.into_iter().chain(adapters.into_iter().map(|a| a.port)) {
        let state = control_socket::request(control_socket::adapter(&port)?, "controllers")
            .and_then(|json| Ok(serde_json::from_str(&json)?))
            .map_err(|e| unavailable(&port, e));
        result.push(Adapter { port, state });
    }
    Ok(result)
}

#[derive(Clone)]
enum Action {
    Control { port: String, request: String },
    Accessory { id: String, request: String },
    Wifi(WifiChange),
    Launch(Launch),
    Hide,
}

#[derive(Clone)]
enum WifiChange {
    On(String),
    Off,
    Mode(wifi::Preference),
}

impl WifiChange {
    fn apply(self) -> io::Result<()> {
        // The desktop stays unprivileged. Only invoke the installed CLI,
        // never a checkout, PATH lookup or a shell command from the menu.
        let receipt = fs::read_to_string("/var/lib/xax/installed-files")
            .map_err(|_| io::Error::other("Install Xax before changing Wi-Fi settings"))?;
        let binary = receipt
            .lines()
            .find(|path| matches!(*path, "/usr/local/bin/xax" | "/var/lib/xax/xax"))
            .ok_or_else(|| io::Error::other("Missing installed Xax executable"))?;
        let mut cmd = Command::new("/usr/bin/pkexec");
        cmd.args(["--disable-internal-agent", binary, "wifi"]);
        match self {
            Self::On(name) => cmd.args(["on", &name]),
            Self::Off => cmd.arg("off"),
            Self::Mode(mode) => cmd.args(["mode", mode.name()]),
        };
        let output = cmd.stdin(Stdio::null()).output().map_err(|e| {
            io::Error::other(format!("Cannot open Wi-Fi authorization with pkexec: {e}"))
        })?;
        match output.status.code() {
            Some(0) => Ok(()),
            Some(126) => Err(io::Error::other("Wi-Fi change cancelled")),
            Some(127) => Err(io::Error::other(
                "Wi-Fi change needs administrator approval",
            )),
            _ => Err(io::Error::other(
                String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .next_back()
                    .unwrap_or("Wi-Fi change failed. Check xax wifi status")
                    .to_owned(),
            )),
        }
    }
}

#[derive(Default, PartialEq, Eq)]
struct View {
    adapters: Vec<Adapter>,
    wifi: Option<wifi::Settings>,
    changing_wifi: bool,
    launching_diagnostics: bool,
    watching: bool,
    renaming: bool,
    error: Option<String>,
}

impl View {
    fn count(&self) -> usize {
        self.adapters
            .iter()
            .filter_map(|a| a.state.as_ref().ok())
            .map(|s| s.controllers.len())
            .sum()
    }

    fn pairing(&self) -> bool {
        self.adapters
            .iter()
            .any(|a| a.state.as_ref().is_ok_and(|s| s.pairing_seconds > 0))
    }
}

struct Tray {
    view: Arc<View>,
    icons: icon::Pixmaps,
    menu_icons: menu::Icons,
    led_on: bool,
    actions: SyncSender<Action>,
    online: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Theme {
    Default,
    Dark,
    Light,
}

impl Theme {
    fn from_portal(scheme: u32) -> Self {
        match scheme {
            1 => Self::Dark,
            2 => Self::Light,
            _ => Self::Default,
        }
    }
}

// The appearance portal is optional. Subscribe before the initial read so a
// change during login isn't lost, and keep it off the adapter polling loop.
async fn watch_theme(scheme: Arc<AtomicU32>) -> zbus::Result<()> {
    const NAMESPACE: &str = "org.freedesktop.appearance";
    const KEY: &str = "color-scheme";
    let bus = Connection::session().await?;
    let settings = Proxy::new(
        &bus,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .await?;
    let mut changes = settings
        .receive_signal_with_args("SettingChanged", &[(0, NAMESPACE), (1, KEY)])
        .await?;
    let apply = |value: OwnedVariant| {
        scheme.store(u32::try_from(value).unwrap_or_default(), Ordering::Relaxed);
    };
    if let Ok(value) = settings.call("ReadOne", &(NAMESPACE, KEY)).await {
        apply(value);
    }
    while let Some(message) = changes.next().await {
        if let Ok((_, _, value)) = message.body().deserialize::<(&str, &str, OwnedVariant)>() {
            apply(value);
        }
    }
    Ok(())
}

fn run(hidden: &Path) -> io::Result<()> {
    if hidden.try_exists()? {
        return Ok(());
    }
    // A second launch is harmless. An atomic installer upgrade can start the
    // new executable while the old instance notices its removal and exits.
    let exe = fs::File::open("/proc/self/exe")?;
    let name = format!("xax.tray.{}.{}", Uid::effective(), exe.metadata()?.ino());
    let _instance = match UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name)?) {
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Ok(()),
        result => result?,
    };
    let stop = crate::stop_signals()?;
    let (actions, events) = mpsc::sync_channel(4);
    let online = Arc::new(AtomicBool::new(true));
    let mut view = Arc::new(View::default());
    let mut theme = Theme::Default;
    let tray = Tray {
        view: view.clone(),
        icons: icon::pixmaps(0, theme == Theme::Light),
        menu_icons: menu::Icons::new(theme),
        led_on: true,
        actions,
        online: online.clone(),
    };
    // Share one D-Bus worker between the tray and desktop appearance signals.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let scheme = Arc::new(AtomicU32::new(0));
    runtime.spawn(watch_theme(scheme.clone()));
    // The panel can appear after XDG autostart or restart during the session.
    // Menu actions don't use activation tokens, so don't delay clicks waiting for one.
    let service = tray
        .assume_sni_available(true)
        .xdg_token_timeout(Duration::ZERO);
    let handle = runtime
        .block_on(service.spawn())
        .map_err(io::Error::other)?;
    let mut failure: Option<(Instant, String)> = None;
    type Worker = Option<std::thread::JoinHandle<io::Result<()>>>;
    let mut change: Worker = None;
    let mut diagnostics: Worker = None;
    let mut watch: Worker = None;
    let mut rename: Worker = None;
    while !stop.load(Ordering::Relaxed) && !hidden.try_exists()? && exe.metadata()?.nlink() != 0 {
        for worker in [&mut change, &mut diagnostics, &mut watch, &mut rename] {
            if let Some(job) = worker.take_if(|job| job.is_finished())
                && let Err(e) = job
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("Tray worker stopped unexpectedly")))
            {
                failure = Some((Instant::now() + Duration::from_secs(15), e.to_string()));
            }
        }
        let mut pairing = false;
        if online.load(Ordering::Relaxed) {
            let adapters = scan();
            let settings = wifi::settings();
            let next = View {
                error: failure
                    .as_ref()
                    .filter(|(until, _)| Instant::now() < *until)
                    .map(|(_, message)| message.clone())
                    .or_else(|| {
                        adapters
                            .as_ref()
                            .err()
                            .or(settings.as_ref().err())
                            .map(ToString::to_string)
                    }),
                adapters: adapters.unwrap_or_default(),
                wifi: settings.ok(),
                changing_wifi: change.is_some(),
                launching_diagnostics: diagnostics.is_some(),
                watching: watch.is_some(),
                renaming: rename.is_some(),
            };
            let next_theme = Theme::from_portal(scheme.load(Ordering::Relaxed));
            pairing = next.pairing();
            let theme_changed = next_theme != theme;
            if pairing || next != *view || theme_changed {
                // Rasterize outside the D-Bus callbacks. Only the badge depends on the count.
                let icons = (next.count() != view.count() || theme_changed)
                    .then(|| icon::pixmaps(next.count(), next_theme == Theme::Light));
                let menu_icons = theme_changed.then(|| menu::Icons::new(next_theme));
                theme = next_theme;
                view = Arc::new(next);
                runtime.block_on(handle.update(|tray| {
                    if let Some(icons) = icons {
                        tray.icons = icons;
                    }
                    if let Some(menu_icons) = menu_icons {
                        tray.menu_icons = menu_icons;
                    }
                    tray.led_on = !pairing;
                    tray.view = view.clone();
                }));
            }
        }
        // Match the receiver's 500 ms blink without polling adapters faster.
        // Restore the light even if a menu action interrupts the first half.
        let poll = Duration::from_secs(1);
        let event = if pairing {
            let first = events.recv_timeout(poll / 2);
            runtime.block_on(handle.update(|tray| tray.led_on = true));
            match first {
                Err(RecvTimeoutError::Timeout) => events.recv_timeout(poll / 2),
                event => event,
            }
        } else {
            events.recv_timeout(poll)
        };
        // Never perform socket I/O on the panel's D-Bus callbacks.
        let result = match event {
            Ok(Action::Control { port, request }) => {
                control_socket::request(control_socket::adapter(&port)?, &request).map(drop)
            }
            Ok(Action::Accessory { id, request }) => control_socket::accessory(&id)
                .and_then(|address| control_socket::request(address, &request))
                .map(drop),
            Ok(Action::Wifi(request)) => {
                // Keep polling controllers while the desktop prompts for
                // authorization and systemd releases the previous session.
                if change.is_none() {
                    failure = None;
                    change = Some(std::thread::spawn(move || request.apply()));
                }
                continue;
            }
            Ok(Action::Launch(launch)) => {
                // A terminal may stay attached until it closes. Keep status,
                // diagnostics and dialogs independent of each other and polling.
                let worker = match launch {
                    Launch::Diagnostics { .. } if change.is_some() => continue,
                    Launch::Diagnostics { .. } => &mut diagnostics,
                    Launch::Status => &mut watch,
                    Launch::Rename { .. } => &mut rename,
                };
                if worker.is_none() {
                    failure = None;
                    *worker = Some(std::thread::spawn(move || launch.run()));
                }
                continue;
            }
            Ok(Action::Hide) => hide(hidden),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => continue,
        };
        failure = result
            .err()
            .map(|e| (Instant::now() + Duration::from_secs(15), e.to_string()));
    }
    runtime.block_on(handle.shutdown());
    Ok(())
}
