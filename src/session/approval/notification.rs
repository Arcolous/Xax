// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Optional freedesktop desktop actions. Never connect a privileged process to
//! the user's session bus. A missing helper or dismissed banner gives no consent.
use nix::unistd::{Uid, User};
use std::{
    io::{self, Read},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    task::Poll,
    time::Duration,
};

pub(super) struct Notification {
    child: Child,
    recipient: Uid,
}

fn recipient() -> Option<Uid> {
    let driver = Uid::effective();
    if driver.is_root() {
        crate::logind::active_user()
    } else {
        Some(driver)
    }
}

impl Notification {
    pub fn show(title: &str, body: &str, remaining: Duration) -> io::Result<Self> {
        let uid = recipient().ok_or_else(|| io::Error::other("no active local desktop user"))?;
        let mut command = Command::new("/usr/bin/notify-send");
        if Uid::effective().is_root() {
            let user =
                User::from_uid(uid)?.ok_or_else(|| io::Error::other("unknown desktop user"))?;
            let runtime = format!("/run/user/{uid}");
            command
                .uid(uid.as_raw())
                .gid(user.gid.as_raw())
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", user.dir)
                .env("XDG_RUNTIME_DIR", &runtime)
                .env(
                    "DBUS_SESSION_BUS_ADDRESS",
                    format!("unix:path={runtime}/bus"),
                );
        }
        let child = command
            .args([
                "--app-name=Xax",
                "--icon=input-gaming",
                "--transient",
                "--action=approve=Approve",
                "--action=deny=Deny",
            ])
            .arg(format!("--expire-time={}", remaining.as_millis().max(1)))
            .args([title, body])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            recipient: uid,
        })
    }

    // Accept only an explicit button from this request and recheck the
    // active seat at dispatch. A closed banner leaves the CLI request live.
    pub fn poll(&mut self) -> io::Result<Poll<Option<bool>>> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(Poll::Pending);
        };
        if !status.success() || recipient() != Some(self.recipient) {
            return Ok(Poll::Ready(None));
        }
        let output = self.child.stdout.take().unwrap();
        crate::set_nonblocking(&output)?;
        let mut reply = Vec::new();
        output.take(16).read_to_end(&mut reply)?;
        Ok(Poll::Ready(match reply.as_slice() {
            b"approve\n" => Some(true),
            b"deny\n" => Some(false),
            _ => None,
        }))
    }
}

impl Drop for Notification {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
