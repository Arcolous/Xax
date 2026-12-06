//! Supervise one active Xbox adapter. Each USB enumeration gets a fresh session.
use crate::usb::{self, Adapter};
use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub fn run(port: Option<&str>, stop: &AtomicBool, serve: impl FnMut(Adapter) -> io::Result<()>) {
    supervise(port, stop, usb::adapters, serve, || {
        thread::sleep(Duration::from_millis(500))
    });
}

struct Failure {
    message: String,
    delay: Duration,
    retry_at: Instant,
}

fn supervise(
    port: Option<&str>,
    stop: &AtomicBool,
    mut scan: impl FnMut() -> io::Result<Vec<Adapter>>,
    mut serve: impl FnMut(Adapter) -> io::Result<()>,
    mut wait: impl FnMut(),
) {
    let mut failures: HashMap<PathBuf, Failure> = HashMap::new();
    let mut scan_error = None;
    let waiting = match port {
        Some(p) => format!("Waiting for an Xbox Wireless Adapter on {p}"),
        None => "Waiting for an Xbox Wireless Adapter on any USB port".into(),
    };
    println!("{waiting}");
    while !stop.load(Ordering::Relaxed) {
        let adapters = match scan() {
            Ok(adapters) => {
                scan_error = None;
                adapters
            }
            Err(e) => {
                let message = e.to_string();
                if scan_error.as_ref() != Some(&message) {
                    eprintln!("USB discovery: {message}; continuing to watch");
                    scan_error = Some(message);
                }
                wait();
                continue;
            }
        };
        failures.retain(|node, _| adapters.iter().any(|a| &a.node == node));
        for a in adapters {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            if port.is_some_and(|p| p != a.port)
                || failures
                    .get(&a.node)
                    .is_some_and(|f| Instant::now() < f.retry_at)
            {
                continue;
            }
            let location = a.port.clone();
            let node = a.node.clone();
            let result = serve(a);
            if stop.load(Ordering::Relaxed) {
                return;
            }
            match result {
                Err(e) if !usb::disconnected(&e) => {
                    let message = e.to_string();
                    let previous = failures.get(&node);
                    let delay = previous.map_or(Duration::from_secs(2), |f| {
                        (f.delay * 2).min(Duration::from_secs(30))
                    });
                    if previous.is_none_or(|f| f.message != message) {
                        eprintln!("Adapter on {location}: {message}; will retry");
                    }
                    failures.insert(
                        node,
                        Failure {
                            message,
                            delay,
                            retry_at: Instant::now() + delay,
                        },
                    );
                }
                _ => {
                    println!("Adapter on {location} disconnected. {waiting}");
                    failures.remove(&node);
                    // Discard snapshots taken before the blocking session.
                    break;
                }
            }
        }
        wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(port: &str, number: u16) -> Adapter {
        Adapter {
            port: port.into(),
            pid: "02e6".into(),
            node: format!("/dev/bus/usb/005/{number:03}").into(),
            driver: None,
        }
    }

    #[test]
    fn starts_empty_and_follows_reenumeration_across_ports() {
        let stop = AtomicBool::new(false);
        let mut scans = [
            Ok(vec![]),
            Ok(vec![adapter("5-3", 12)]),
            Err(io::ErrorKind::Interrupted.into()),
            Ok(vec![]),
            Ok(vec![adapter("5-4", 13)]),
            Ok(vec![adapter("5-4", 14)]),
        ]
        .into_iter();
        let mut ports = Vec::new();
        supervise(
            None,
            &stop,
            || scans.next().expect("unexpected scan"),
            |a| {
                ports.push(a.port);
                match ports.len() {
                    1 => Err(io::Error::from_raw_os_error(nix::libc::ESHUTDOWN)),
                    2 => Err(io::Error::from_raw_os_error(nix::libc::ENODEV)),
                    _ => {
                        stop.store(true, Ordering::Relaxed);
                        Ok(())
                    }
                }
            },
            || {},
        );
        assert_eq!(ports, ["5-3", "5-4", "5-4"]);
    }

    #[test]
    fn busy_adapter_does_not_starve_another_or_delay_a_new_usb_node() {
        let stop = AtomicBool::new(false);
        let mut scans = [
            vec![adapter("5-3", 12)],
            vec![adapter("5-3", 12), adapter("5-4", 13)],
            vec![adapter("5-3", 14)],
        ]
        .into_iter();
        let mut attempts = Vec::new();
        supervise(
            None,
            &stop,
            || Ok(scans.next().expect("unexpected scan")),
            |a| {
                attempts.push(a.node);
                if attempts.len() == 3 {
                    stop.store(true, Ordering::Relaxed);
                }
                Err(io::Error::from_raw_os_error(nix::libc::EBUSY))
            },
            || {},
        );
        assert_eq!(
            attempts,
            [
                adapter("5-3", 12).node,
                adapter("5-4", 13).node,
                adapter("5-3", 14).node
            ]
        );
    }

    #[test]
    fn explicit_port_stays_pinned_and_sigterm_can_stop_an_idle_watcher() {
        let stop = AtomicBool::new(false);
        supervise(
            Some("5-3"),
            &stop,
            || Ok(vec![adapter("5-4", 13)]),
            |_| panic!("claimed the wrong socket"),
            || stop.store(true, Ordering::Relaxed),
        );
    }
}
