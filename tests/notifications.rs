// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Run the driver's approval test against a private desktop and the real notify-send.
use nix::unistd::Uid;
use std::{
    collections::HashMap,
    error::Error,
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
};
use zbus::{
    OwnedVariant, block_on,
    connection::Builder,
    object_server::{ResponseDispatchNotifier, SignalEmitter},
};

const PATH: &str = "/org/freedesktop/Notifications";
const ACTIONS: [Option<&str>; 4] = [None, Some("deny"), Some("approve"), Some("approve")];

struct Notice {
    app: String,
    title: String,
    body: String,
    actions: Vec<String>,
    timeout: i32,
}

#[derive(Default)]
struct Desktop {
    notices: Vec<Notice>,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Desktop {
    fn get_capabilities(&self) -> Vec<&str> {
        vec!["actions", "body"]
    }

    fn get_server_information(&self) -> (&str, &str, &str, &str) {
        ("test", "Xax", "1", "1.2")
    }

    #[allow(clippy::too_many_arguments)] // Freedesktop Notify signature
    fn notify(
        &mut self,
        app: String,
        _replaces: u32,
        _icon: String,
        title: String,
        body: String,
        actions: Vec<String>,
        _hints: HashMap<String, OwnedVariant>,
        timeout: i32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> ResponseDispatchNotifier<u32> {
        let action = ACTIONS.get(self.notices.len()).copied().flatten();
        self.notices.push(Notice {
            app,
            title,
            body,
            actions,
            timeout,
        });
        let id = self.notices.len() as u32;
        // notify-send needs the returned ID before it can act on a signal.
        let signals = emitter.to_owned();
        ResponseDispatchNotifier::followed_by(id, emitter.connection(), async move {
            if let Some(action) = action {
                Self::action_invoked(&signals, id, action).await.unwrap();
            }
            Self::notification_closed(&signals, id, 2).await.unwrap();
        })
    }

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action: &str)
    -> zbus::Result<()>;

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

struct PrivateBus(Child);

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires a regular user, dbus-daemon and notify-send with actions"]
fn desktop_approval_buttons() -> Result<(), Box<dyn Error>> {
    assert!(!Uid::effective().is_root(), "run as a regular user");
    // The kernel removes an abstract socket even if the test aborts.
    let mut nonce = [0; 8];
    openssl::rand::rand_bytes(&mut nonce)?;
    let address = format!(
        "unix:abstract=xax-notify-{:016x}",
        u64::from_ne_bytes(nonce)
    );
    let mut bus = PrivateBus(
        Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .arg(format!("--address={address}"))
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut ready = String::new();
    BufReader::new(bus.0.stdout.take().unwrap()).read_line(&mut ready)?;
    assert!(ready.starts_with(&address), "private D-Bus failed to start");
    let address = ready.trim();
    let connection = block_on(
        Builder::address(address)
            .serve_at(PATH, Desktop::default())
            .name("org.freedesktop.Notifications")
            .build(),
    )?;

    // Keep the caller's session untouched. Only the simulated driver and its
    // notify-send children inherit this bus address.
    let mut driver = Command::new(env!("CARGO"));
    driver.args(["test", "--locked", "--bin", "xax"]);
    if !cfg!(debug_assertions) {
        driver.arg("--release");
    }
    let result = driver
        .args(["--", "--ignored", "--exact"])
        .arg("session::approval::tests::desktop_notification_actions_require_explicit_consent")
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        .env("XAX_TEST_NOTIFICATION_BUS", address)
        .status()?;
    assert!(result.success(), "driver approval test failed");

    let desktop = block_on(connection.object_server().interface::<_, Desktop>(PATH))?;
    let desktop = block_on(desktop.get());
    assert_eq!(desktop.notices.len(), ACTIONS.len());
    for (i, notice) in desktop.notices.iter().enumerate() {
        assert_eq!(notice.app, "Xax");
        assert!(notice.body.starts_with("Uncertified device. "));
        assert_eq!(notice.actions, ["approve", "Approve", "deny", "Deny"]);
        assert!((1..=60_000).contains(&notice.timeout));
        if i == 3 {
            assert_eq!(notice.title, "Allow Chatpad keyboard input?");
            assert!(notice.body.contains("keyboard shortcuts"));
        } else {
            assert_eq!(notice.title, "Approve wireless device?");
            assert!(notice.body.contains("started pairing"));
        }
    }
    Ok(())
}
