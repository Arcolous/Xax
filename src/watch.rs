// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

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

pub enum Target<'a> {
    Usb(Option<&'a str>),
    Card(&'a mut dyn FnMut() -> io::Result<()>),
    Supplement {
        name: &'a str,
        managed: bool,
        card: &'a mut dyn FnMut() -> io::Result<()>,
        standby: &'a dyn Fn(),
    },
}

// An unbound integrated receiver should not keep an opted-in card idle.
pub fn dongle_present(adapters: &[Adapter]) -> bool {
    adapters
        .iter()
        .any(|a| a.supports_wifi() || a.driver.as_deref() == Some("usbfs"))
}

// An incomplete USB scan is not a hotplug event. Keep the current radio
// selection until a successful scan and log a persistent error only once.
#[derive(Default)]
pub(crate) struct Discovery(Option<String>);

impl Discovery {
    pub fn observe(&mut self, scan: io::Result<Vec<Adapter>>) -> Option<Vec<Adapter>> {
        match scan {
            Ok(adapters) => {
                self.0 = None;
                Some(adapters)
            }
            Err(e) => {
                let message = e.to_string();
                if self.0.as_ref() != Some(&message) {
                    eprintln!("USB discovery: {message}; continuing to watch");
                    self.0 = Some(message);
                }
                None
            }
        }
    }
}

pub fn run(
    target: Target<'_>,
    stop: &AtomicBool,
    serve: impl FnMut(Adapter) -> io::Result<()>,
) -> io::Result<()> {
    if let Err(e) = crate::session::gamepads::foreground() {
        eprintln!("Cannot keep gamepads across radio switches: {e}");
    }
    supervise(target, stop, usb::adapters, serve, || {
        thread::sleep(Duration::from_millis(500))
    })
}

struct Failure {
    message: String,
    delay: Duration,
    retry_at: Option<Instant>,
}

fn supervise(
    mut target: Target<'_>,
    stop: &AtomicBool,
    mut scan: impl FnMut() -> io::Result<Vec<Adapter>>,
    mut serve: impl FnMut(Adapter) -> io::Result<()>,
    mut wait: impl FnMut(),
) -> io::Result<()> {
    let mut failures: HashMap<PathBuf, Failure> = HashMap::new();
    let mut discovery = Discovery::default();
    let mut using_dongle = false;
    if let Target::Usb(port) = target {
        println!(
            "Waiting for an Xbox Wireless Adapter on {}",
            port.unwrap_or("any USB port")
        );
    }
    while !stop.load(Ordering::Relaxed) {
        // An explicit card override has no dependency on USB discovery,
        // even when the card session has to be recreated after sleep.
        if let Target::Card(card) = &mut target {
            card()?;
            wait();
            continue;
        }
        let Some(adapters) = discovery.observe(scan()) else {
            wait();
            continue;
        };
        failures.retain(|node, _| adapters.iter().any(|a| &a.node == node));
        if let Target::Supplement {
            name,
            managed,
            card,
            standby,
        } = &mut target
        {
            if !dongle_present(&adapters) {
                using_dongle = false;
                card()?;
                wait();
                continue;
            }
            if !using_dongle {
                standby();
                println!("Xbox receiver preferred. {name} will resume after unplug.");
                using_dongle = true;
            }
            // Never race the per-device systemd units or change their backend.
            if *managed {
                wait();
                continue;
            }
        }
        for a in adapters {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if matches!(target, Target::Usb(Some(p)) if p != a.port)
                || failures.get(&a.node).is_some_and(|f| match f.retry_at {
                    Some(at) => Instant::now() < at,
                    None => a.driver.is_none(),
                })
            {
                continue;
            }
            let location = a.port.clone();
            let node = a.node.clone();
            let result = serve(a);
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            match result {
                Err(e) if !usb::disconnected(&e) => {
                    let message = e.to_string();
                    let previous = failures.get(&node);
                    let delay = previous.map_or(Duration::from_secs(2), |f| {
                        (f.delay * 2).min(Duration::from_secs(30))
                    });
                    let replug = usb::needs_replug(&e);
                    if replug {
                        eprintln!("Adapter on {location}: {message}");
                    } else if previous.is_none_or(|f| f.message != message) {
                        eprintln!("Adapter on {location}: {message}; will retry");
                    }
                    failures.insert(
                        node,
                        Failure {
                            message,
                            delay,
                            retry_at: (!replug).then(|| Instant::now() + delay),
                        },
                    );
                }
                _ => {
                    println!("Adapter on {location} disconnected.");
                    failures.remove(&node);
                    // Discard snapshots taken before the blocking session.
                    break;
                }
            }
        }
        wait();
    }
    Ok(())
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
    fn failed_scans_neither_start_the_card_nor_force_a_handoff() {
        let mut discovery = Discovery::default();
        for _ in 0..2 {
            assert!(
                discovery
                    .observe(Err(io::ErrorKind::Interrupted.into()))
                    .is_none()
            );
        }
        assert!(discovery.0.is_some());
        assert!(dongle_present(
            &discovery.observe(Ok(vec![adapter("5-2", 1)])).unwrap()
        ));
        assert!(discovery.0.is_none());
        assert!(!dongle_present(&discovery.observe(Ok(vec![])).unwrap()));
    }

    #[test]
    fn forced_card_survives_resume_without_polling_or_claiming_usb() -> io::Result<()> {
        let stop = AtomicBool::new(false);
        let mut sessions = 0;
        supervise(
            Target::Card(&mut || {
                sessions += 1;
                if sessions == 2 {
                    stop.store(true, Ordering::Relaxed);
                }
                Ok(())
            }),
            &stop,
            || panic!("unexpected USB scan"),
            |_| panic!("unexpected receiver session"),
            || {},
        )?;
        assert_eq!(sessions, 2);
        Ok(())
    }

    #[test]
    fn card_setup_error_is_surfaced_without_restarting_or_changing_radio() {
        let result = supervise(
            Target::Supplement {
                name: "wlan0",
                managed: false,
                standby: &|| {},
                card: &mut || Err(io::ErrorKind::PermissionDenied.into()),
            },
            &AtomicBool::new(false),
            || Ok(vec![]),
            |_| panic!("unexpected receiver session"),
            || panic!("unexpected retry"),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn opt_in_card_yields_to_first_dongle_and_returns_only_after_last_unplug() -> io::Result<()> {
        use std::cell::RefCell;
        for managed in [false, true] {
            let stop = AtomicBool::new(false);
            let mut scans = [
                Ok(vec![]),
                Ok(vec![adapter("5-3", 12)]),
                Ok(vec![adapter("5-3", 12), adapter("5-4", 13)]),
                Err(io::ErrorKind::Interrupted.into()),
                Ok(vec![adapter("5-4", 13)]),
                Ok(vec![]),
            ]
            .into_iter();
            let log = RefCell::new(Vec::new());
            let mut starts = 0;
            let mut card = || {
                starts += 1;
                log.borrow_mut().push("card".to_owned());
                if starts == 2 {
                    stop.store(true, Ordering::Relaxed);
                }
                Ok(())
            };
            supervise(
                Target::Supplement {
                    name: "wlan0",
                    managed,
                    standby: &|| {},
                    card: &mut card,
                },
                &stop,
                || scans.next().unwrap(),
                |a| {
                    log.borrow_mut().push(a.port);
                    Ok(())
                },
                || {},
            )?;
            if managed {
                assert_eq!(log.into_inner(), ["card", "card"]);
            } else {
                assert_eq!(log.into_inner(), ["card", "5-3", "5-3", "5-4", "card"]);
            }
            assert!(scans.next().is_none());
        }
        Ok(())
    }

    #[test]
    fn plugged_at_start_and_receiver_errors_never_start_the_card() {
        let stop = AtomicBool::new(false);
        let mut integrated = adapter("3-1", 1);
        integrated.pid = "02f9".into();
        assert!(!dongle_present(std::slice::from_ref(&integrated)));
        integrated.driver = Some("usbfs".into());
        assert!(dongle_present(&[integrated]));
        for managed in [false, true] {
            stop.store(false, Ordering::Relaxed);
            supervise(
                Target::Supplement {
                    name: "wlan0",
                    managed,
                    standby: &|| {},
                    card: &mut || panic!("unexpected wireless fallback"),
                },
                &stop,
                || Ok(vec![adapter("5-3", 12)]),
                |_| {
                    assert!(!managed);
                    Err(io::ErrorKind::PermissionDenied.into())
                },
                || stop.store(true, Ordering::Relaxed),
            )
            .unwrap();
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
            Target::Usb(None),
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
        )
        .unwrap();
        assert_eq!(ports, ["5-3", "5-4", "5-4"]);
    }

    #[test]
    fn failed_warm_reprobe_waits_for_replug_or_external_bind_without_blocking_other_ports() {
        let stop = AtomicBool::new(false);
        let mut bound = adapter("5-3", 12);
        bound.driver = Some("mt76x2u".into());
        let mut scans = [
            vec![adapter("5-3", 12)],
            vec![adapter("5-3", 12), adapter("5-4", 13)],
            vec![bound],
            vec![adapter("5-3", 14)],
        ]
        .into_iter();
        let mut seen = Vec::new();
        supervise(
            Target::Usb(None),
            &stop,
            || Ok(scans.next().unwrap()),
            |a| {
                seen.push((a.node, a.driver));
                if seen.len() == 4 {
                    stop.store(true, Ordering::Relaxed);
                }
                Err(io::Error::other(usb::Replug))
            },
            || {},
        )
        .unwrap();
        assert_eq!(seen[1].0, adapter("5-4", 13).node);
        assert_eq!(seen[2].1.as_deref(), Some("mt76x2u"));
        assert_eq!(seen[3].0, adapter("5-3", 14).node);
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
            Target::Usb(None),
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
        )
        .unwrap();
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
            Target::Usb(Some("5-3")),
            &stop,
            || Ok(vec![adapter("5-4", 13)]),
            |_| panic!("claimed the wrong socket"),
            || stop.store(true, Ordering::Relaxed),
        )
        .unwrap();
    }
}
