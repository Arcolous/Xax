// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Desktop tools run without elevation, shell expansion or blocking the menu.
use crate::{bonds, control_socket, session::DeviceTarget, wire::Mac};
use std::{
    env,
    io::{self, IsTerminal, Write},
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone)]
pub(super) enum Launch {
    Diagnostics {
        report_only: bool,
    },
    Status,
    Rename {
        port: String,
        id: Mac,
        nickname: Option<String>,
    },
}

impl Launch {
    pub fn run(self) -> io::Result<()> {
        match self {
            Self::Diagnostics { report_only } => {
                let mut args = vec!["wifi", "diagnose", "--from-tray"];
                if report_only {
                    args.push("--report-only");
                }
                launch(&args)
            }
            Self::Status => launch(&["status", "--watch"]),
            Self::Rename { port, id, nickname } => {
                rename(&port, &crate::hex(&id), nickname.as_deref())
            }
        }
    }
}

// Prefer the user's desktop default. Older systems may only provide the
// emulator itself. Each option below accepts a command followed by argv.
const TERMINALS: &[(&str, &[&str])] = &[
    ("xdg-terminal-exec", &["--"]),
    ("x-terminal-emulator", &["-e"]),
    ("konsole", &["-e"]),
    ("ptyxis", &["--"]),
    ("gnome-terminal", &["--"]),
    ("kgx", &["--"]),
    ("xfce4-terminal", &["-x"]),
    ("mate-terminal", &["-x"]),
    ("alacritty", &["-e"]),
    ("kitty", &[]),
    ("foot", &[]),
    ("wezterm", &["start", "--"]),
    ("xterm", &["-e"]),
];

fn terminal(program: &str, options: &[&str], exe: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command.args(options).arg(exe).args(args);
    command
}

fn launch(args: &[&str]) -> io::Result<()> {
    let exe = env::current_exe()?;
    for &(program, options) in TERMINALS {
        match terminal(program, options, &exe, args).status() {
            Ok(status) if status.success() => return Ok(()),
            Ok(_) => return Err(io::Error::other("Terminal command failed")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("Cannot open a terminal"))
}

fn save_name(port: &str, id: &str, value: &str) -> io::Result<()> {
    let name = value.trim_end_matches(['\r', '\n']);
    if name.starts_with('-') {
        return Err(io::Error::other("Nicknames cannot start with a dash"));
    }
    bonds::validate_name(name)?;
    control_socket::request(
        control_socket::adapter(port)?,
        &format!("rename {id} {name}"),
    )?;
    Ok(())
}

fn rename(port: &str, id: &str, nickname: Option<&str>) -> io::Result<()> {
    let mut dialogs = ["zenity", "kdialog"];
    if env::var("XDG_CURRENT_DESKTOP")
        .is_ok_and(|desktop| desktop.split(':').any(|d| d.eq_ignore_ascii_case("kde")))
    {
        dialogs.reverse();
    }
    let current = nickname.unwrap_or_default();
    for program in dialogs {
        let mut dialog = Command::new(program);
        if program == "zenity" {
            dialog
                .args(["--entry", "--title=Xax", "--text=Device nickname"])
                .arg(format!("--entry-text={current}"));
        } else {
            dialog.args(["--title", "Xax", "--inputbox", "Device nickname", current]);
        }
        let output = match dialog.stdin(Stdio::null()).output() {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        return match output.status.code() {
            Some(0) => save_name(
                port,
                id,
                std::str::from_utf8(&output.stdout).map_err(io::Error::other)?,
            ),
            Some(1) => Ok(()), // Cancel
            _ => Err(io::Error::other("Could not open the rename dialog")),
        };
    }
    launch(&["tray", "--rename", port, id])
}

// A terminal is enough on desktops without either optional dialog helper.
pub(super) fn prompt_name(port: &str, id: &str) -> io::Result<()> {
    if !matches!(DeviceTarget::parse(id), Some(DeviceTarget::Device(_)))
        || !io::stdin().is_terminal()
    {
        return Err(io::Error::other("Expected a device ID and a terminal"));
    }
    loop {
        print!("New nickname for {id} (Enter to cancel): ");
        io::stdout().flush()?;
        let mut line = String::new();
        io::stdin().read_line(&mut line)?;
        if line.trim().is_empty() {
            return Ok(());
        }
        match save_name(port, id, &line) {
            Ok(()) => return Ok(()),
            Err(e) => eprintln!("Could not rename device ({e})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_receives_the_exact_executable_and_no_shell_or_elevation() {
        let exe = Path::new("/home/test/Xax $bin 'test'/xax");
        for &(program, options) in TERMINALS {
            let args = ["wifi", "diagnose", "--from-tray", "--report-only"];
            let command = terminal(program, options, exe, &args);
            assert_eq!(command.get_program(), program);
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(args[..options.len()], *options);
            assert_eq!(args[options.len()], exe);
            assert_eq!(
                args[options.len() + 1..],
                ["wifi", "diagnose", "--from-tray", "--report-only"]
            );
        }
    }
}
