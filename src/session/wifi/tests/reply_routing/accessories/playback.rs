// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Replay sanitized Series uplink timing. The Xbox One traffic, GIP payloads,
//! injection of missed wakes and lost ACKs are simulated, not a simultaneous
//! two-controller trace. Only the recording AP and test PCM pipes see data.
use super::*;

type Sim<'a> = Session<'a, Wifi<Recording>>;

// xax-diagnostic-7bfcb29d3722d39a.jsonl.pcapng, 18013719..22868587 us.
// Uplink deltas (us), including the transition into and out of idle.
const IDLE: &[u32] = &[
    0, 7960, 7967, 7967, 7999, 8108, 7993, 7994, 7973, 7984, 7978, 8011, 7989, 8000, 7963, 65066,
    65023, 64947, 65008, 65021, 65039, 64917, 65014, 65039, 65021, 64993, 65003, 64885, 64986,
    65040, 65006, 65019, 65004, 64995, 64944, 64998, 65002, 65115, 65010, 65105, 64814, 65045,
    65004, 64989, 65018, 64949, 64990, 65023, 65006, 65016, 65015, 64876, 65070, 64973, 65014,
    65149, 64893, 65011, 65004, 64923, 65000, 64989, 65011, 64984, 65038, 64967, 64996, 65035,
    65011, 65011, 65027, 64979, 65027, 64976, 64987, 65019, 64985, 64981, 65048, 64969, 65038,
    65006, 64988, 65066, 64899, 64932, 8066, 7974, 8080, 7960, 7968, 8007, 7997, 7997, 8101, 7965,
    7969, 7909, 7999, 8025, 8092, 7922,
];

struct Playback {
    speaker: File,
    next: Instant,
    pn: u64,
    periods: u64,
}

impl Playback {
    fn start(s: &mut Sim<'_>) -> io::Result<Self> {
        let now = two_pads(s, [5500; 2])?;
        update(s, now)?;
        update(s, now)?;
        let at = |ms| now + Duration::from_millis(ms);
        let mut pn = 2;
        let mut send = |s: &mut Sim<'_>, data: &[u8], ms| {
            pn += 1;
            s.wifi_packet(&mut encrypted(SECOND, 2, pn, data), at(ms))
        };
        send(s, &hello(1, 0x045e, 0x0111, [1, 0, 0, 0]), 8)?;
        update(s, at(8))?;
        drain(s, 2)?;
        s.clients
            .0
            .get_mut(&2)
            .unwrap()
            .endpoints
            .get_mut(&1)
            .unwrap()
            .record_input = true;
        let desc = metadata::class_example("Windows.Xbox.Input.Headset", &[], &[9, 9], &[]);
        send(s, &gip::packet(4, SYSTEM | 1, 2, &desc), 16)?;
        drain(s, 2)?;
        tick_audio_on(s, 2, at(24))?;
        drain(s, 2)?;
        send(s, &gip::packet(8, SYSTEM | 1, 3, &[1, 4]), 48)?;
        drain(s, 2)?;
        let (playback, speaker) = crate::audio::audio_pipe()?;
        s.clients
            .0
            .get_mut(&2)
            .unwrap()
            .endpoints
            .get_mut(&1)
            .unwrap()
            .audio
            .as_mut()
            .unwrap()
            .attach_test_pipes(
                Some(crate::audio::Microphone::open(at(56))?.1),
                Some(playback),
                at(56),
            );
        send(s, &gip::packet(8, SYSTEM | 1, 4, &[0, 4, 0, 80, 80]), 56)?;
        update(s, at(56))?;
        assert!(s.clients.0[&2].reply_access() == Access::Playback);
        assert!(s.r.peers[&1].route.installed);
        Ok(Self {
            speaker,
            next: at(64),
            pn,
            periods: 0,
        })
    }

    fn until(&mut self, s: &mut Sim<'_>, end: Instant) -> io::Result<()> {
        while self.next <= end {
            let now = self.next;
            self.next += crate::audio::INTERVAL;
            self.periods += 1;
            self.speaker.write_all(&[0; 384])?;
            tick_audio_on(s, 2, now)?;
            // Stress the sender with one missed wake in five, comparable
            // to the local replacement fraction during the incident.
            if !self.periods.is_multiple_of(5) {
                self.pn += 1;
                let mut mic = [0; 386];
                mic[..2].copy_from_slice(&384u16.to_le_bytes());
                let data = gip::packet(0x60, SYSTEM | 1, self.periods as u8, &mic);
                s.wifi_packet(&mut encrypted(SECOND, 2, self.pn, &data), now)?;
            }
            s.expire_wifi(now)?;
            s.update_reply_station(now, Duration::ZERO)?;
        }
        Ok(())
    }

    fn check(&self, s: &Sim<'_>, yielded: u64) {
        let a = s.r.peers[&2].audio.get();
        assert!(a.submitted > 0);
        let waiting = s.r.peers[&2].pending.borrow().len() as u64;
        assert_eq!(waiting, u64::from(self.periods.is_multiple_of(5)));
        assert_eq!(a.superseded, (self.periods - 1) / 5 + yielded);
        assert_eq!(a.submitted + a.superseded + waiting, self.periods);
        assert!(s.clients.0[&2].reply_access() == Access::Playback);
        assert!(s.clients.0.values().all(|c| c.input_ready()));
        assert_eq!(s.clients.0.len(), 2);
    }
}

#[test]
fn captured_idle_and_sustained_return_during_chat_playback() -> io::Result<()> {
    for policy in [RadioPolicy::CARD, mt7922_card().card_policy(FULL_TX)] {
        let mut r = radio(policy);
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let mut speaker = Playback::start(&mut s)?;
        let mut t = speaker.next;
        let mut pn = 3;
        let count = s.clients.0[&1].rx_stats.report_count();
        // After the captured 16 reports, sustain the measured 8 ms cadence.
        for (i, us) in IDLE.iter().copied().chain([8000; 512]).enumerate() {
            t += Duration::from_micros(us.into());
            speaker.until(&mut s, t)?;
            let mut data = match i {
                23 | 25 | 39 | 43 | 55 | 61 | 79 => {
                    pn += 1;
                    encrypted(
                        FIRST,
                        9,
                        pn,
                        &gip::packet(3, SYSTEM, i as u8, &[0x80, 0, 0, 0]),
                    )
                }
                0..86 => packet(FIRST, if i == 15 { 0x31c8 } else { 0x11c8 }, &[0, 0]),
                _ => {
                    pn += 1;
                    encrypted(
                        FIRST,
                        9,
                        pn,
                        &gip::packet(0x20, 0, (i - 84) as u8, &[1; 44]),
                    )
                }
            };
            s.wifi_packet(&mut data, t)?;
            if i == 85 {
                assert_eq!(s.clients.0[&1].rx_stats.report_count(), count);
            }
        }
        assert_eq!(s.clients.0[&1].rx_stats.report_count(), count + 16 + 512);
        speaker.until(&mut s, t + Duration::from_millis(8))?;
        speaker.check(&s, 0);
        s.r.close_reply_station()?;
    }
    Ok(())
}

// xax-diagnostic-1bcfee1683866710.jsonl.pcapng, 9112903..9161488 us.
// Sizes and fragment boundaries from the accompanying GIP diagnostics.
#[test]
fn captured_series_reconnect_during_playback_with_a_lost_partial_ack() -> io::Result<()> {
    for lose_ack in [false, true] {
        let mut r = radio(mt7922_card().card_policy(FULL_TX));
        let mut s = Session::new(
            &mut r,
            false,
            Instant::now(),
            Bonds::fixture([FIRST, SECOND]),
        );
        let mut speaker = Playback::start(&mut s)?;
        let base = speaker.next + Duration::from_millis(2150);
        // Let the real inactivity timer expire with just the other pad awake.
        speaker.until(&mut s, base)?;
        update(&mut s, base)?;
        assert!(!s.r.peers.contains_key(&1));
        assert!(s.clients.0[&2].input_ready());
        s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), base)?;
        finish_install(&mut s, base)?;
        let blob = metadata::example(
            "Windows.Xbox.Input.Gamepad",
            &[0; 99],
            &[],
            &[(0x20, 44, 0x10), (9, 9, 8)],
            (5, 9),
            &[],
        );
        assert_eq!(blob.len(), 236);
        let first = [&[4, 0xf0, 2, 122, 0xec, 1][..], &blob[..122]].concat();
        let last = [&[4, 0xb0, 2, 114, 122][..], &blob[122..]].concat();
        let delay = if lose_ack { 40_000 } else { 0 };
        let mut send = |s: &mut Sim<'_>, us, data: &[u8]| -> io::Result<_> {
            let t = base + Duration::from_micros(us);
            speaker.until(s, t)?;
            s.r.io.frames.take();
            let mut f = if data.is_empty() {
                packet(FIRST, 0x11c8, &[0, 0])
            } else {
                packet(FIRST, 0x1188, data)
            };
            s.wifi_packet(&mut f, t)?;
            s.update_reply_station(t, Duration::ZERO)?;
            Ok(s.r
                .io
                .frames
                .take()
                .into_iter()
                .filter(|v| v[0] == 0x88)
                .map(|v| v[26..].to_vec())
                .collect::<Vec<_>>())
        };
        send(&mut s, 0, &hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]))?;
        let before = s.r.peers[&2].audio.get().submitted;
        send(&mut s, 8103, &[])?;
        send(&mut s, 14393, &[])?;
        let ack = send(&mut s, 24505, &first)?;
        assert_eq!(
            ack,
            [vec![1, SYSTEM, 2, 9, 0, 4, SYSTEM, 122, 0, 0, 0, 114, 0]]
        );
        s.clients
            .0
            .get_mut(&1)
            .unwrap()
            .endpoints
            .get_mut(&0)
            .unwrap()
            .rx
            .set_fragment_time(base + Duration::from_micros(24_505));
        // In the fault case postpone the next poll and fragment until
        // the first cumulative ACK has been repeated on a live wake.
        let retry = send(&mut s, 32607 + delay, &[])?;
        if lose_ack {
            assert_eq!(retry, ack);
        } else {
            assert!(retry.is_empty());
        }
        assert_eq!(
            send(&mut s, 40625 + delay, &last)?,
            [vec![1, SYSTEM, 2, 9, 0, 4, SYSTEM, 236, 0, 0, 0, 0, 0]]
        );
        send(&mut s, 48585 + delay, &[4, 0xa0, 2, 0, 0xec, 1])?;
        if !lose_ack {
            // No competing PCM from Hello through the captured terminator.
            assert_eq!(s.r.peers[&2].audio.get().submitted, before);
        }
        let at = base + Duration::from_micros(49_000 + delay);
        drain_at(&mut s, 1, at)?;
        confirm_key(&mut s, 1, FIRST, 9, 2, at)?;
        finish_series(&mut s, at)?;
        speaker.until(&mut s, base + Duration::from_millis(120))?;
        // Six extra replacements. Two of the eight deadlines inside
        // the guard already missed their simulated microphone wake.
        speaker.check(&s, 6);
        assert_eq!(s.clients.0[&1].rx_stats.report_count(), 1);
        s.r.close_reply_station()?;
    }
    Ok(())
}

#[test]
fn a_stalled_identify_cannot_keep_extending_another_players_audio_pause() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let mut speaker = Playback::start(&mut s)?;
    let base = speaker.next + Duration::from_millis(2150);
    speaker.until(&mut s, base)?;
    update(&mut s, base)?;
    s.wifi_packet(&mut packet(FIRST, 0, &[0; 14]), base)?;
    finish_install(&mut s, base)?;
    let hello = hello(0, 0x045e, 0x0b12, [5, 9, 2709, 0]);
    s.wifi_packet(&mut packet(FIRST, 0x1188, &hello), base)?;
    update(&mut s, base)?;
    // Keep polling without ever providing metadata. Every fresh poll
    // is eligible to request room, even after the first window ends.
    let initial = s.r.peers[&2].audio.get().submitted;
    for n in 1..=62 {
        let t = base + crate::audio::INTERVAL * n;
        let before = s.r.peers[&2].audio.get().submitted;
        speaker.until(&mut s, t)?;
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[0, 0]), t)?;
        update(&mut s, t)?;
        let sent = s.r.peers[&2].audio.get().submitted;
        if n <= 8 {
            assert_eq!(sent, initial);
        } else if !speaker.periods.is_multiple_of(5) {
            // Each available microphone wake carries a period after
            // 64 ms and until the next normal Identify retry at 500 ms.
            assert_eq!(sent, before + 1);
        }
    }
    assert!(s.r.peers[&1].setup);
    assert!(s.clients.0[&2].input_ready());
    assert!(s.clients.0[&2].reply_access() == Access::Playback);
    s.r.close_reply_station()
}

// Simulate the onset of the observed silence. Two missed 65 ms idle
// polls should buy one quiet audio period, not extend the idle deadline.
#[test]
fn local_playback_pressure_can_yield_one_period_for_a_silent_player() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let mut speaker = Playback::start(&mut s)?;
    let start = speaker.next;
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[0, 0]), start)?;
    speaker.until(&mut s, start + Duration::from_millis(128))?;
    assert_eq!(s.r.peers[&2].audio.get().submitted, 14);
    speaker.until(&mut s, start + Duration::from_millis(224))?;
    // 29 deadlines, 5 missed microphone wakes, one period yielded.
    assert_eq!(s.r.peers[&2].audio.get().submitted, 23);
    assert_eq!(s.r.peers[&1].last_seen, start);
    let report = gip::packet(0x20, 0, 2, &[1; 44]);
    s.wifi_packet(
        &mut encrypted(FIRST, 9, 4, &report),
        start + Duration::from_millis(225),
    )?;
    assert_eq!(s.clients.0[&1].rx_stats.report_count(), 2);
    speaker.until(&mut s, start + Duration::from_millis(256))?;
    assert_eq!(s.r.peers[&2].audio.get().submitted, 26);
    s.r.close_reply_station()
}

#[test]
fn unplug_during_another_players_setup_defers_the_station_change_only() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let mut speaker = Playback::start(&mut s)?;
    let at = speaker.next;
    speaker.until(&mut s, at)?;
    // Model an independent installation in progress on slot one.
    s.r.peers.get_mut(&1).unwrap().setup = true;
    s.wifi_packet(
        &mut encrypted(
            SECOND,
            2,
            speaker.pn + 1,
            &gip::packet(3, SYSTEM | 1, 8, &[0]),
        ),
        at + Duration::from_millis(8),
    )?;
    assert!(s.clients.0[&2].reply_access() == Access::Alone);
    let count = s.clients.0[&2].rx_stats.report_count();
    for n in 2..=30 {
        let now = at + Duration::from_millis(8 * n);
        s.wifi_packet(
            &mut encrypted(
                SECOND,
                2,
                speaker.pn + n,
                &gip::packet(0x20, 0, n as u8, &[1; 14]),
            ),
            now,
        )?;
        update(&mut s, now)?;
        assert!(!s.r.peers[&2].route.enabled);
    }
    assert_eq!(s.clients.0[&2].rx_stats.report_count(), count + 29);
    s.r.peers.get_mut(&1).unwrap().setup = false;
    update(&mut s, at + Duration::from_millis(245))?;
    assert!(s.r.peers[&2].route.installed);
    s.r.close_reply_station()
}

#[test]
fn only_optional_fast_replies_yield_to_a_crowded_speaker() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let mut speaker = Playback::start(&mut s)?;
    let start = speaker.next;
    let at = |ms| start + Duration::from_millis(ms);
    let initial = s.clients.0[&1].rx_stats.report_count();
    // Establish the direct station on the pad over an active stream.
    for n in 1..=80u64 {
        let now = at(8 * n);
        speaker.until(&mut s, now)?;
        let before = s.r.peers[&1].sequence.get();
        let pressed = gip::packet(0x20, 0, (n + 1) as u8, &[1; 44]);
        s.wifi_packet(&mut encrypted(FIRST, 9, n + 3, &pressed), now)?;
        if n == 65 {
            assert!(s.r.peers[&1].route.confirmed);
        }
        if n >= 66 {
            let sent = before != s.r.peers[&1].sequence.get();
            if n == 66 {
                assert!(!sent);
            }
            if n == 67 {
                assert!(sent);
            }
        }
    }
    assert_eq!(s.clients.0[&1].rx_stats.report_count(), initial + 80);
    assert!(s.r.io.playback_attempts.borrow().iter().all(|once| !once));
    let t = at(8 * 80 + 65);
    speaker.until(&mut s, t)?;
    let before = s.r.peers[&1].sequence.get();
    s.wifi_packet(&mut packet(FIRST, 0x11c8, &[0, 0]), t)?;
    assert_ne!(before, s.r.peers[&1].sequence.get());
    s.r.close_reply_station()
}

#[test]
fn idle_rejoin_before_first_report_survives_measured_playback_gaps() -> io::Result<()> {
    let mut r = radio(mt7922_card().card_policy(FULL_TX));
    let mut s = Session::new(
        &mut r,
        false,
        Instant::now(),
        Bonds::fixture([FIRST, SECOND]),
    );
    let mut speaker = Playback::start(&mut s)?;
    let mut t = speaker.next;
    for us in [261_549, 261_964, 389_525] {
        s.wifi_packet(&mut packet(FIRST, 0x11c8, &[0, 0]), t)?;
        t += Duration::from_micros(us);
        speaker.until(&mut s, t)?;
        update(&mut s, t)?;
        assert!(s.r.peers[&1].route.installed);
        assert!(!s.r.peers[&1].route.confirmed);
    }
    speaker.until(&mut s, t + Duration::from_millis(130))?;
    update(&mut s, t + Duration::from_millis(130))?;
    assert!(!s.r.peers[&1].route.installed);
    assert!(s.clients.0[&1].gamepad_ready());
    s.r.close_reply_station()
}
