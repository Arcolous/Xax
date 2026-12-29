// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;
use crate::{
    bonds::Bonds,
    gip::{self, SYSTEM},
    metadata,
    radio::{Radio, synthetic_slim::with_original_radio},
    security::LinkKey,
    session::tests::{command, controller_packets, hello},
    trust::Issuer,
    wire,
};
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixStream;

const MAC: Mac = [2; 6];

fn local_key() -> Bond {
    Bond {
        issuer: Issuer::Unknown,
        ..Bonds::fixture([MAC]).credential(MAC).unwrap()
    }
}

// Start after Finished, which the synthetic GIP exchanges test separately.
fn setup(s: &mut Session<Radio>, bond: Bond) -> io::Result<()> {
    let pkt = controller_packets(s.r.mac);
    s.event(&pkt(0, &[]))?;
    s.event(&pkt(
        0x88,
        &hello(0, bond.vendor, bond.product, [1, 0, 0, 0]),
    ))?;
    let ep = s
        .clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&0)
        .unwrap();
    ep.record_input = true;
    ep.key = Some((LinkKey::new([0x55; 16]), 3, bond));
    s.event(&pkt(0x88, &[]))?;
    if s.clients.0.contains_key(&1) {
        s.event(&pkt(0x70, &wire::ENCRYPT_CONFIRM))?;
        s.event(&pkt(0x4188, &gip::packet(4, SYSTEM, 2, &metadata::SAMPLE)))?;
    }
    Ok(())
}

fn request(s: &Session<Radio>, kind: Permission) -> String {
    let prompt = s.clients.0[&1].approval.as_ref().unwrap();
    assert_eq!(prompt.info.kind, kind);
    let tray = s.controllers(Instant::now());
    assert_eq!(tray.approvals.len(), 1);
    let action = &tray.approvals[0];
    assert_eq!(action.slot, 1);
    assert_eq!(action.kind, kind);
    assert_eq!(action.request, prompt.info.request);
    assert_eq!(
        (action.vendor, action.product),
        (prompt.bond.vendor, prompt.bond.product)
    );
    assert!(s.controllers(prompt.until).approvals.is_empty());
    prompt.info.request.clone()
}

#[test]
#[ignore = "requires Linux Unix stream sockets"]
fn linux_status_waiter_receives_actionable_progress_before_pairing_ends() -> io::Result<()> {
    with_original_radio(|radio, _| {
        let pkt = controller_packets(radio.mac);
        let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([]));
        let (waiter, reader) = UnixStream::pair()?;
        reader.set_read_timeout(Some(Duration::from_secs(1)))?;
        s.wait_for_pairing(Instant::now(), waiter)?;
        s.event(&pkt(0x70, &[0x70, 1]))?;
        setup(&mut s, local_key())?;
        let code = request(&s, Permission::Device);
        let mut reader = BufReader::new(reader);
        let mut info = String::new();
        reader.read_line(&mut info)?;
        assert!(info.contains("Uncertified device.") && info.contains(&code));
        s.decide(&code, false, Instant::now())?;
        info.clear();
        reader.read_line(&mut info)?;
        assert!(info.starts_with("ERR Pairing denied"));
        Ok(())
    })
}

#[test]
fn denial_timeout_and_cancellation_never_accept_a_stale_answer() -> io::Result<()> {
    with_original_radio(|radio, _| {
        let pkt = controller_packets(radio.mac);
        let mut s = Session::new(radio, false, Instant::now(), Bonds::fixture([]));
        let mut old = String::new();
        for action in ["deny", "timeout", "stop", "disconnect"] {
            s.start_pairing(Instant::now())?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            setup(&mut s, local_key())?;
            let code = request(&s, Permission::Device);
            let info = command(&mut s, "paired")?;
            assert!(info.contains("Uncertified device.") && info.contains(&code));
            assert!(s.decide(&old, true, Instant::now()).is_err());
            assert!(s.decide(&code, true, s.pair.until).is_err());
            let extra = hello(2, 0x045e, 0x02f3, [1, 0, 0, 0]);
            s.event(&pkt(0x4188, &extra))?;
            assert_eq!(s.clients.0[&1].endpoints.len(), 1);
            assert!(!s.clients.0[&1].connected());
            match action {
                "deny" => assert!(command(&mut s, &format!("deny {code}"))?.starts_with("OK ")),
                "timeout" => {
                    s.pair.until = Instant::now();
                    s.tick()?;
                }
                "stop" => assert!(command(&mut s, "pair --stop")?.starts_with("OK ")),
                _ => s.link_lost(1, "test disconnect")?,
            }
            assert!(s.clients.0.is_empty());
            assert!(s.bonds.paired().is_empty());
            assert!(!s.bonds.admits(MAC, Instant::now()));
            assert!(s.decide(&code, true, Instant::now()).is_err());
            old = code;
        }
        Ok(())
    })
}

#[test]
fn changed_key_needs_a_new_invitation_and_does_not_inherit_permissions() -> io::Result<()> {
    with_original_radio(|radio, _| {
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-change-{}", crate::hex(&salt)));
        let ap = radio.mac;
        let pkt = controller_packets(ap);
        let mut bonds = Bonds::load(&dir, ap)?;
        let old = local_key();
        let new = Bond {
            fingerprint: [2; 32],
            ..old
        };
        let now = Instant::now();
        bonds.invite(MAC, now);
        assert!(!bonds.authorize(MAC, old, now)?);
        bonds.approve(MAC, old, now)?;
        bonds.set_chatpad(MAC, true)?;
        let mut s = Session::new(radio, false, now, bonds);
        setup(&mut s, new)?;
        assert!(s.clients.0.is_empty());
        for answer in [false, true] {
            s.start_pairing(Instant::now())?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            setup(&mut s, new)?;
            let code = request(&s, Permission::Device);
            assert!(s.clients.0[&1].chatpad.is_none());
            s.decide(&code, answer, Instant::now())?;
            let saved = Bonds::load(&dir, ap)?;
            if answer {
                assert!(saved.credential(MAC) == Some(new));
                assert_eq!(saved.paired()[&MAC].chatpad, None);
            } else {
                assert!(s.clients.0.is_empty());
                assert!(saved.credential(MAC) == Some(old));
                assert_eq!(saved.paired()[&MAC].chatpad, Some(true));
            }
        }
        std::fs::remove_dir_all(dir)
    })
}

#[test]
fn chatpad_is_independent_persistent_and_revocable_during_play() -> io::Result<()> {
    with_original_radio(|radio, _| {
        let ap = radio.mac;
        let pkt = controller_packets(ap);
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-chatpad-{}", crate::hex(&salt)));
        let mut bonds = Bonds::load(&dir, ap)?;
        let now = Instant::now();
        bonds.invite(MAC, now);
        bonds.approve(MAC, local_key(), now)?;
        let mut s = Session::new(radio, false, now, bonds);
        setup(&mut s, local_key())?;
        s.event(&pkt(0x4188, &gip::packet(0x20, 0, 3, &[0; 14])))?;
        assert!(s.clients.0[&1].input_ready());
        let meta = attach_chatpad(&mut s)?;
        let code = request(&s, Permission::Chatpad);
        assert!(s.clients.0[&1].endpoints[&2].hid.is_none());
        let key = |seq| pkt(0x4188, &gip::packet(0x0b, SYSTEM | 2, seq, &[1]));
        s.event(&key(7))?;
        assert!(s.clients.0[&1].endpoints[&2].hid.is_none());
        assert!(command(&mut s, &format!("deny {code}"))?.starts_with("OK "));
        assert_eq!(Bonds::load(&dir, ap)?.paired()[&MAC].chatpad, Some(false));
        assert!(command(&mut s, "paired")?.contains("Uncertified device  ·  Chatpad off"));
        assert!(s.clients.0[&1].approval.is_none());
        assert!(s.clients.0[&1].input_ready());
        assert!(s.decide(&code, true, Instant::now()).is_err());
        assert!(command(&mut s, "chatpad 1 on")?.starts_with("OK "));
        assert_eq!(Bonds::load(&dir, ap)?.paired()[&MAC].chatpad, Some(true));
        let reader = s.clients.0[&1].endpoints[&2]
            .recorded_hid
            .as_ref()
            .unwrap()
            .try_clone()?;
        let mut bytes = [0; 32];
        assert!(reader.recv(&mut bytes).is_err());
        s.event(&key(8))?;
        let n = reader.recv(&mut bytes)?;
        assert_eq!(&bytes[6..n], &[1]);
        assert!(command(&mut s, "chatpad 020202020202 off")?.starts_with("OK "));
        assert!(s.clients.0[&1].endpoints[&2].hid.is_none());
        s.event(&pkt(0x4188, &meta))?;
        s.event(&key(9))?;
        assert!(s.clients.0[&1].endpoints[&2].hid.is_none());
        assert!(s.clients.0[&1].approval.is_none());
        assert!(s.clients.0[&1].input_ready());
        std::fs::remove_dir_all(dir)
    })
}

#[test]
fn supplemental_chatpad_decisions_are_connection_local() -> io::Result<()> {
    with_original_radio(|radio, _| {
        let ap = radio.mac;
        let pkt = controller_packets(ap);
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-borrowed-{}", crate::hex(&salt)));
        let mut bonds = Bonds::load(&dir, ap)?;
        let now = Instant::now();
        bonds.invite(MAC, now);
        bonds.approve(MAC, local_key(), now)?;
        let file = dir.join(crate::hex(&ap));
        let original = std::fs::read(&file)?;
        let mut s = Session::new(radio, false, now, bonds);
        s.read_only = true;
        setup(&mut s, local_key())?;
        s.event(&pkt(0x4188, &gip::packet(0x20, 0, 3, &[0; 14])))?;
        for cmd in [
            "pair",
            "pair --wait",
            "unpair 1",
            "rename 1 X",
            "rumble 1 off",
        ] {
            assert!(command(&mut s, cmd)?.starts_with("ERR "));
        }
        attach_chatpad(&mut s)?;
        let old = request(&s, Permission::Chatpad);
        s.poll_approvals(Instant::now() + Duration::from_secs(61));
        assert!(s.decide(&old, true, Instant::now()).is_err());
        assert!(s.clients.0[&1].endpoints[&2].hid.is_none());
        assert!(command(&mut s, "chatpad 1 on")?.contains("connection only"));
        assert_eq!(
            s.controllers(Instant::now()).paired.unwrap()[0].chatpad,
            Some(true)
        );
        assert!(s.clients.0[&1].endpoints[&2].hid.is_some());
        assert_eq!(std::fs::read(file)?, original);
        s.link_lost(1, "test disconnect")?;
        setup(&mut s, local_key())?;
        assert!(s.clients.0[&1].chatpad.is_none());
        std::fs::remove_dir_all(dir)
    })
}

#[test]
#[ignore = "run cargo test --locked --test notifications -- --ignored for a private session bus"]
fn desktop_notification_actions_require_explicit_consent() -> io::Result<()> {
    assert!(!nix::unistd::Uid::effective().is_root());
    assert_eq!(
        std::env::var("XAX_TEST_NOTIFICATION_BUS"),
        std::env::var("DBUS_SESSION_BUS_ADDRESS")
    );
    assert!(std::env::var_os("XAX_TEST_NOTIFICATION_BUS").is_some());
    with_original_radio(|radio, _| {
        let ap = radio.mac;
        let pkt = controller_packets(ap);
        let mut salt = [0; 8];
        openssl::rand::rand_bytes(&mut salt)?;
        let dir = std::env::temp_dir().join(format!("xax-notify-{}", crate::hex(&salt)));
        let mut s = Session::new(radio, false, Instant::now(), Bonds::load(&dir, ap)?);
        let wait = |s: &mut Session<Radio>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                s.poll_approvals(Instant::now());
                if !s.clients.0.values().any(|c| {
                    c.approval
                        .as_ref()
                        .is_some_and(|p| p.notification.is_some())
                }) {
                    break;
                }
                assert!(Instant::now() < deadline, "notification action timed out");
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        for answer in ["dismiss", "deny", "approve"] {
            s.start_pairing(Instant::now())?;
            s.event(&pkt(0x70, &[0x70, 1]))?;
            setup(&mut s, local_key())?;
            let code = request(&s, Permission::Device);
            wait(&mut s);
            match answer {
                "dismiss" => {
                    assert_eq!(request(&s, Permission::Device), code);
                    assert!(s.bonds.paired().is_empty());
                    s.decide(&code, false, Instant::now())?;
                }
                "deny" => {
                    assert!(s.clients.0.is_empty());
                    assert!(s.bonds.paired().is_empty());
                }
                _ => {
                    assert!(s.bonds.credential(MAC) == Some(local_key()));
                    assert!(s.clients.0[&1].approval.is_none());
                }
            }
        }
        s.event(&pkt(0x4188, &gip::packet(0x20, 0, 3, &[0; 14])))?;
        attach_chatpad(&mut s)?;
        wait(&mut s);
        assert!(s.clients.0[&1].endpoints[&2].hid.is_some());
        assert_eq!(Bonds::load(&dir, ap)?.paired()[&MAC].chatpad, Some(true));
        std::fs::remove_dir_all(dir)
    })
}

fn attach_chatpad(s: &mut Session<Radio>) -> io::Result<Vec<u8>> {
    let pkt = controller_packets(s.r.mac);
    let report = [
        5, 1, 9, 6, 0xa1, 1, 5, 7, 9, 4, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 1, 0x81, 2, 0xc0,
    ];
    let mut hid = vec![9, 0x21, 0x11, 1, 0, 1, 0x22, report.len() as u8, 0];
    hid.extend(report);
    let blob = metadata::class_example("Windows.Xbox.Input.Chatpad", &hid, &[], &[]);
    let meta = gip::packet(4, SYSTEM | 2, 2, &blob);
    s.event(&pkt(0x4188, &hello(2, 0x045e, 0x02f3, [1, 0, 0, 0])))?;
    s.clients
        .0
        .get_mut(&1)
        .unwrap()
        .endpoints
        .get_mut(&2)
        .unwrap()
        .record_input = true;
    s.event(&pkt(0x4188, &meta))?;
    Ok(meta)
}
