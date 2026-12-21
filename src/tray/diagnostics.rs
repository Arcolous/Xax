//! Open the ordinary guided command as the desktop user. Pass the absolute
//! executable and its arguments separately, including for paths with spaces.
use std::{env, io, path::Path, process::Command};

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

fn terminal(program: &str, options: &[&str], exe: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .args(options)
        .arg(exe)
        .args(["wifi", "diagnose", "--from-tray"]);
    command
}

pub(super) fn launch() -> io::Result<()> {
    let exe = env::current_exe()?;
    for &(program, options) in TERMINALS {
        match terminal(program, options, &exe).status() {
            Ok(status) if status.success() => return Ok(()),
            Ok(_) => return Err(io::Error::other("terminal failed")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no terminal available"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_receives_the_exact_executable_and_no_shell_or_elevation() {
        let exe = Path::new("/home/test/Xax $bin 'test'/xax");
        for &(program, options) in TERMINALS {
            let command = terminal(program, options, exe);
            assert_eq!(command.get_program(), program);
            let args: Vec<_> = command.get_args().collect();
            assert_eq!(args[..options.len()], *options);
            assert_eq!(args[options.len()], exe);
            assert_eq!(
                args[options.len() + 1..],
                ["wifi", "diagnose", "--from-tray"]
            );
        }
    }
}
