//! Optional ownership of a disconnected NetworkManager station during a run.
//! No saved connection or permanent managed setting is changed.
use super::interface;
use std::{fs, io, os::unix::process::CommandExt, path::Path, process::Command};

fn nmcli(args: &[&str]) -> io::Result<String> {
    let result = Command::new("/usr/bin/nmcli")
        .args(["--wait", "4", "--colors", "no"])
        .args(args)
        .env("LC_ALL", "C")
        // Ctrl-C belongs to Xax. Let an in-progress set/reset finish.
        .process_group(0)
        .output()?;
    if !result.status.success() {
        return Err(io::Error::other(format!(
            "nmcli failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&result.stdout).trim().to_owned())
}

fn supports_reset(version: &str) -> bool {
    let mut parts = version.split('.').map(str::parse::<u32>);
    matches!((parts.next(), parts.next()), (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (1, 58))
}

fn state(name: &str) -> io::Result<u32> {
    nmcli(&["-g", "GENERAL.STATE", "device", "show", name])?
        .split_whitespace()
        .next()
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| io::Error::other("cannot determine NetworkManager device state"))
}

pub(super) struct Pause<'a> {
    name: &'a str,
    index: u32,
}

impl<'a> Pause<'a> {
    pub fn start(name: &'a str, index: u32) -> io::Result<Self> {
        // Both the client and daemon must support clearing a runtime
        // override. Forcing 'managed yes' on exit would set a new override.
        let version = nmcli(&["--version"])?;
        if !version
            .split_whitespace()
            .next_back()
            .is_some_and(supports_reset)
            || !supports_reset(&nmcli(&["-g", "VERSION", "general", "status"])?)
        {
            return Err(io::Error::other(
                "--pause-nm requires NetworkManager and nmcli 1.58+",
            ));
        }
        let path = Path::new("/sys/class/net").join(name);
        if state(name)? != 30
            || interface::index(&path)? != index
            || fs::read_to_string(path.join("operstate"))?.trim() != "down"
            || fs::read_to_string(path.join("carrier"))?.trim() != "0"
        {
            return Err(io::Error::other(
                "--pause-nm needs a disconnected, managed Wi-Fi station",
            ));
        }
        // Arm cleanup before the operation in case its D-Bus reply is lost.
        let guard = Self { name, index };
        nmcli(&["device", "set", name, "managed", "no"])?;
        if state(name)? != 10 || interface::index(&path)? != index {
            return Err(io::Error::other(
                "NetworkManager did not release the idle station",
            ));
        }
        println!("NetworkManager paused on {name} for this session.");
        Ok(guard)
    }

    fn restore(&self) -> io::Result<()> {
        let path = Path::new("/sys/class/net").join(self.name);
        if interface::index(&path)? != self.index {
            return Err(io::Error::other("station identity changed"));
        }
        if state(self.name)? == 10 {
            nmcli(&["device", "set", self.name, "managed", "reset"])?;
            println!(
                "NetworkManager runtime override removed from {}.",
                self.name
            );
        }
        Ok(())
    }
}

impl Drop for Pause<'_> {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            eprintln!(
                "Could not restore {}: {e}. Check the interface before running sudo nmcli device set {} managed reset",
                self.name, self.name
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_requires_runtime_reset_support() {
        for version in ["", "1", "1.56.2", "unknown", "1.5.80"] {
            assert!(!supports_reset(version));
        }
        for version in ["1.58.0", "1.58.1-3.fc45", "1.60.0", "2.0.0"] {
            assert!(supports_reset(version));
        }
    }
}
