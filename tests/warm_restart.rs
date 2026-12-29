// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Opt-in physical USB test. Run with one previously paired controller powered on.
use std::{
    env, fs,
    io::{self, BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

struct Driver(Child);
impl Driver {
    fn stop(&mut self) -> io::Result<()> {
        if self.0.try_wait()?.is_none() {
            // This is our own unreaped child, so its PID cannot have been recycled.
            if unsafe { nix::libc::kill(self.0.id() as i32, nix::libc::SIGTERM) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) {
            if let Some(status) = self.0.try_wait()? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(io::Error::other(format!("driver exited {status}")))
                };
            }
            thread::sleep(Duration::from_millis(25));
        }
        Err(io::Error::other(
            "driver did not shut down within eight seconds",
        ))
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
fn cycle(port: &str, timeout: Duration) -> io::Result<Duration> {
    let start = Instant::now();
    let mut command = Command::new(env!("CARGO_BIN_EXE_xax"));
    command.args(["run", port]);
    let image = env::var_os("XAX_TEST_FIRMWARE");
    if let Some(path) = &image {
        command.arg("--usb-firmware").arg(path);
    }
    let mut driver = Driver(command.stdout(Stdio::piped()).spawn()?);
    let output = driver.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut warm = false;
        #[derive(Clone, Copy, PartialEq)]
        enum Stage {
            Metadata,
            Certificate,
            Finished,
            ReplySubmitted,
            ProtectedMetadata,
        }
        let mut stages = std::collections::BTreeMap::new();
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            eprintln!("  {line}");
            if line == "MT76 firmware cold upload" {
                let _ = sender.send(Err(io::Error::other("adapter required a cold upload")));
            }
            if (image.is_some() && line == "MT76 firmware warm reset")
                || (image.is_none() && line.starts_with("Xbox Wireless over Linux Wi-Fi on "))
            {
                warm = true;
            }
            let Some((device, event)) = line.rsplit_once(": ") else {
                continue;
            };
            let Some(address) = device
                .strip_prefix("Slot ")
                .and_then(|s| s.split_whitespace().next())
            else {
                continue;
            };
            let Some((id, "0")) = address.split_once('.') else {
                continue;
            };
            match event {
                "wireless device associated" | "powering off or resetting" => {
                    stages.remove(id);
                }
                event if event.starts_with("Hello ") || event.starts_with("disconnected") => {
                    stages.remove(id);
                }
                event if warm && event.starts_with("accepted ") => {
                    stages.insert(id.to_owned(), Stage::Metadata);
                }
                "verified accessory certificate" if stages.get(id) == Some(&Stage::Metadata) => {
                    stages.insert(id.to_owned(), Stage::Certificate);
                }
                "verified security Finished" if stages.get(id) == Some(&Stage::Certificate) => {
                    stages.insert(id.to_owned(), Stage::Finished);
                }
                "submitted encryption reply, awaiting protected metadata"
                    if stages.get(id) == Some(&Stage::Finished) =>
                {
                    stages.insert(id.to_owned(), Stage::ReplySubmitted);
                }
                event
                    if event.starts_with("verified ")
                        && event.contains(" metadata bytes ")
                        && stages.get(id) == Some(&Stage::ReplySubmitted) =>
                {
                    stages.insert(id.to_owned(), Stage::ProtectedMetadata);
                }
                "first input report delivered" => {
                    let result = if stages.get(id) == Some(&Stage::ProtectedMetadata) {
                        Ok(())
                    } else {
                        Err(io::Error::other(
                            "missing expected backend startup, metadata or encryption before primary input",
                        ))
                    };
                    let _ = sender.send(result);
                }
                _ => {}
            }
        }
    });
    let received = receiver.recv_timeout(timeout);
    let latency = start.elapsed();
    // Allow the first input and queued radio traffic to settle before SIGTERM.
    if matches!(received, Ok(Ok(()))) {
        thread::sleep(Duration::from_millis(500))
    }
    driver.stop()?;
    received.map_err(|e| io::Error::other(format!("controller input was not observed: {e}")))??;
    Ok(latency)
}
#[test]
#[ignore = "requires exclusive USB access, uinput, and one powered-on previously paired controller"]
fn restart_and_reconnect() -> io::Result<()> {
    let port = env::var("XAX_TEST_PORT")
        .map_err(|_| io::Error::other("set XAX_TEST_PORT to the USB port printed by xax probe"))?;
    let cycles = env::var("XAX_TEST_CYCLES")
        .unwrap_or_else(|_| "5".into())
        .parse::<u32>()
        .map_err(io::Error::other)?;
    assert!(cycles > 0);
    let devnum = Path::new("/sys/bus/usb/devices").join(&port).join("devnum");
    let timeout = env::var("XAX_TEST_WAIT_SECS")
        .unwrap_or_else(|_| "65".into())
        .parse::<u64>()
        .map(Duration::from_secs)
        .map_err(io::Error::other)?;
    let original = fs::read_to_string(&devnum)?;
    for i in 1..=cycles {
        eprintln!("Warm restart {i}/{cycles}, USB device {}", original.trim());
        let latency = cycle(&port, timeout)?;
        assert_eq!(
            fs::read_to_string(&devnum)?,
            original,
            "adapter re-enumerated"
        );
        eprintln!(
            "Warm restart {i}/{cycles} passed: first controller input at {:.2}s",
            latency.as_secs_f64()
        );
    }
    Ok(())
}
