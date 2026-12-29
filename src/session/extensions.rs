// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Optional device queries use the authorized control socket, never the
//! public snapshot or the connection's authentication and startup timers.
use super::{Endpoint, Frame, Route, SYSTEM, control_socket, gip, metadata};
use std::{
    collections::BTreeMap,
    fmt::Write,
    io,
    sync::{Arc, OnceLock},
    time::Instant,
};

const CAPABILITIES: u8 = 0;
const TELEMETRY: u8 = 1;
const SERIAL: u8 = 4;

struct Query {
    command: u8,
    peer: Box<dyn io::Write + Send>,
    queue_deadline: Instant,
    sent: Arc<OnceLock<Instant>>,
    transfer: Option<u8>,
}

#[derive(Default)]
pub(super) struct Extended {
    pub advertised: bool,
    pub capabilities: Option<[u8; 32]>,
    pending: Option<Query>,
    output: Option<control_socket::DataReply>,
}

fn supported(map: &[u8; 32], command: u8) -> bool {
    map[usize::from(command / 8)] & (1 << (command % 8)) != 0
}

fn describe(map: &[u8; 32]) -> String {
    format!(
        "bitmap={} telemetry={} serial={}",
        crate::hex(map),
        supported(map, TELEMETRY),
        supported(map, SERIAL)
    )
}

impl Endpoint {
    pub(super) fn control_request(
        &mut self,
        route: &Route,
        peer: impl io::Write + Send + 'static,
        request: &str,
        now: Instant,
    ) {
        let bulk = control_socket::is_data_request(request);
        if bulk
            && (self.extended.output.is_some()
                || self
                    .extended
                    .pending
                    .as_ref()
                    .is_some_and(|q| q.command == TELEMETRY))
        {
            return control_socket::reply(
                peer,
                Err(io::Error::other("data request already pending")),
            );
        }
        let command = match request {
            "capabilities" => CAPABILITIES,
            "serial" => SERIAL,
            "telemetry" => TELEMETRY,
            _ => {
                let result = self.accessory_command(route, request, now);
                if bulk && let Ok(text) = result {
                    self.extended.output =
                        control_socket::DataReply::send(Box::new(peer), text, now);
                } else {
                    control_socket::reply(peer, result);
                }
                return;
            }
        };
        let result = if !self.protected
            || route.index != 0
            || self.start_request.is_some()
            || !self.extended.advertised
        {
            Err(io::Error::other("no ready device with extended commands"))
        } else if let Some(map) = &self.extended.capabilities
            && command == CAPABILITIES
        {
            Ok(describe(map))
        } else if self.extended.pending.is_some() {
            Err(io::Error::other("extended request already pending"))
        } else if command != CAPABILITIES && self.extended.capabilities.is_none() {
            Err(io::Error::other("query capabilities first"))
        } else if self
            .extended
            .capabilities
            .as_ref()
            .is_some_and(|map| !supported(map, command))
        {
            Err(io::Error::other("command not advertised by device"))
        } else {
            let queue_deadline = now + gip::EXTENDED_TIMEOUT;
            let sent = Arc::new(OnceLock::new());
            let packet = self.packet(route.index, gip::EXTENDED, SYSTEM, &[command]);
            let delivery = gip::Delivery::Query {
                expires: queue_deadline,
                sent: sent.clone(),
            };
            if let Err(error) = (route.transmit)(&packet, delivery) {
                return control_socket::reply(peer, Err(error));
            }
            self.extended.pending = Some(Query {
                command,
                peer: Box::new(peer),
                queue_deadline,
                sent,
                transfer: None,
            });
            return;
        };
        control_socket::reply(peer, result);
    }
}

impl Extended {
    pub fn awaiting_response(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|q| q.sent.get().is_some())
    }

    // A large telemetry reply begins with the command and success code.
    // Once accepted, only the matching transfer can complete this query.
    pub fn accept_fragment(&mut self, frame: Frame<'_>) -> bool {
        let Some(query) = &mut self.pending else {
            return false;
        };
        if let Some(sequence) = query.transfer {
            return sequence == frame.sequence;
        }
        if query.command != TELEMETRY
            || !frame.starts_message()
            || !frame.payload.starts_with(&[TELEMETRY, 0])
        {
            return false;
        }
        query.transfer = Some(frame.sequence);
        true
    }

    pub fn flush(&mut self, now: Instant) {
        if self.output.as_mut().is_some_and(|o| o.finished(now)) {
            self.output = None;
        }
    }

    pub fn expire(&mut self, now: Instant, rx: &mut gip::Receiver) {
        let Some(query) = self.pending.as_ref() else {
            return;
        };
        let deadline = match (query.sent.get(), query.transfer) {
            (None, _) => query.queue_deadline,
            (Some(sent), None) => *sent + gip::EXTENDED_TIMEOUT,
            (Some(sent), Some(sequence)) => rx
                .extended_deadline(sequence)
                .unwrap_or(now)
                .min(*sent + gip::TELEMETRY_LIMIT),
        };
        if now >= deadline
            && let Some(query) = self.pending.take()
        {
            if query.transfer.is_some() {
                rx.cancel_extended();
            }
            control_socket::reply(
                query.peer,
                Err(io::Error::other("extended request timed out")),
            );
        }
    }

    pub fn receive(&mut self, frame: Frame<'_>, data: &[u8]) {
        let Some(query) = &self.pending else { return };
        let [command, status, rest @ ..] = data else {
            return;
        };
        if *command != query.command || frame.is_fragment() != query.transfer.is_some() {
            return;
        }
        let reply = match (*command, *status) {
            (_, 1..=4) if rest.is_empty() => Err(io::Error::other(match status {
                1 => "command not supported",
                2 => "device not ready",
                3 => "access denied",
                _ => "device command failed",
            })),
            (CAPABILITIES, 0) => {
                let Some(map) = frame.capabilities() else {
                    return;
                };
                self.capabilities = Some(*map);
                Ok(describe(map))
            }
            (SERIAL, 0) if (12..=32).contains(&rest.len()) => {
                // Preserve wire order. Never print device-supplied terminal controls.
                Ok(if rest.iter().all(u8::is_ascii_graphic) {
                    String::from_utf8_lossy(rest).into_owned()
                } else {
                    format!("0x{}", crate::hex(rest))
                })
            }
            (TELEMETRY, 0)
                if rest.len().is_multiple_of(6) && (rest.len() > 9 * 6) == frame.is_fragment() =>
            {
                let mut output = format!("{} records", rest.len() / 6);
                for &[a, b, c, d, e, f] in rest.as_chunks::<6>().0 {
                    let _ = write!(
                        output,
                        "\n{:04x}={}",
                        u16::from_le_bytes([a, b]),
                        u32::from_le_bytes([c, d, e, f])
                    );
                }
                Ok(output)
            }
            _ => return,
        };
        let query = self.pending.take().unwrap();
        if query.command == TELEMETRY
            && let Ok(text) = reply
        {
            self.output = control_socket::DataReply::send(query.peer, text, Instant::now());
        } else {
            control_socket::reply(query.peer, reply);
        }
    }
}

#[derive(Default)]
struct Sample {
    sequence: u8,
    gaps: u64,
    bytes: Vec<u8>,
    timestamp: Option<u64>,
    delta: Option<u64>,
}

#[derive(Default)]
pub(super) struct Vendor(BTreeMap<u8, Sample>);

impl Vendor {
    // Keep the latest opaque custom data on the authorized control channel.
    // Standard controls, function maps and timestamps have separate owners.
    pub fn observe(
        &mut self,
        profile: &metadata::Profile,
        message: &metadata::Message,
        sequence: u8,
        data: &[u8],
    ) {
        if data.len() > message.maximum {
            return;
        }
        let mut stamp = None;
        let bytes = match message.command {
            0x20 => {
                if !profile.accepts_main_input(data.len()) {
                    return;
                }
                let body = if profile.has_timestamp(data.len()) {
                    let Some((body, timestamp)) =
                        data.split_last_chunk::<{ metadata::DLI_BYTES }>()
                    else {
                        return;
                    };
                    stamp = Some(if profile.big_endian {
                        u64::from_be_bytes(*timestamp)
                    } else {
                        u64::from_le_bytes(*timestamp)
                    });
                    body
                } else {
                    data
                };
                let start = profile.standard_bytes();
                let end = body.len() - usize::from(profile.share) * metadata::SHARE_BYTES;
                if start == end
                    && stamp.is_none()
                    && !message.sequenced
                    && profile.input_max == data.len()
                {
                    return;
                }
                &body[start..end]
            }
            0x26 if profile.overflow_share => {
                let Some((vendor, _)) = data.split_last_chunk::<{ metadata::SHARE_BYTES }>() else {
                    return;
                };
                vendor
            }
            _ => data,
        };
        let sample = self.0.entry(message.command).or_default();
        if message.sequenced
            && sample.sequence != 0
            && sample.sequence.wrapping_add(1).max(1) != sequence
        {
            sample.gaps = sample.gaps.saturating_add(1);
        }
        sample.sequence = sequence;
        sample.bytes.clear();
        sample.bytes.extend_from_slice(bytes);
        sample.delta = stamp
            .zip(sample.timestamp)
            .map(|(new, old)| new.wrapping_sub(old));
        sample.timestamp = stamp;
    }

    pub fn info(&self, messages: &metadata::Messages, args: &[&str]) -> io::Result<String> {
        match args {
            [] => Ok(messages
                .0
                .iter()
                .map(|m| {
                    format!(
                        "0x{:02x} maximum={} upstream={} downstream={} big_endian={} reliable={} sequenced={}",
                        m.command, m.maximum, m.upstream, m.downstream, m.big_endian, m.reliable, m.sequenced
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")),
            [command] => {
                let id = u8::from_str_radix(command.trim_start_matches("0x"), 16)
                    .map_err(|_| io::Error::other("expected a hexadecimal message type"))?;
                let sample = self
                    .0
                    .get(&id)
                    .ok_or_else(|| io::Error::other("no vendor data received"))?;
                let mut output = format!(
                    "sequence={} discontinuities={} data={}",
                    sample.sequence,
                    sample.gaps,
                    crate::hex(&sample.bytes)
                );
                if let Some(timestamp) = sample.timestamp {
                    let _ = write!(output, " dli_ticks={timestamp}");
                    if let Some(delta) = sample.delta {
                        let _ = write!(output, " delta_ticks={delta}");
                    }
                }
                Ok(output)
            }
            _ => Err(io::Error::other("expected vendor [hex-message-type]")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Client, Link, TriggerTest};
    use nix::{fcntl::OFlag, unistd::pipe2};
    use std::{cell::RefCell, fs::File, io::Read, time::Duration};

    fn query(ep: &mut Endpoint, route: &Route, command: &str, now: Instant) -> File {
        let (reader, writer) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).unwrap();
        ep.control_request(route, File::from(writer), command, now);
        File::from(reader)
    }

    fn reply(mut reader: File) -> String {
        // Each test reply fits in one atomic pipe write.
        let mut bytes = [0; 4096];
        let len = reader.read(&mut bytes).unwrap();
        String::from_utf8(bytes[..len].to_vec()).unwrap()
    }

    #[test]
    fn power_and_guide_commands_target_only_the_intended_endpoints() -> io::Result<()> {
        use crate::session::tests::hello;
        let mut client = Client::new([2; 6], Link::open(Instant::now()));
        let mut test = TriggerTest::new(false);
        let writes = RefCell::new(Vec::new());
        let send = |p: &[u8], _| {
            writes.borrow_mut().push(p.to_vec());
            Ok(())
        };
        client.receive(1, &hello(0, 1, 2, [1, 0, 0, 0]), &send, &mut test)?;
        let mut blob = metadata::SAMPLE;
        // Remove LED support from the downstream list.
        let list = 16 + usize::from(blob[16 + 8]);
        let last = list + usize::from(blob[list]);
        assert_eq!(blob[last], 10);
        blob[last] = 11;
        writes.take();
        client.receive(1, &gip::packet(4, SYSTEM, 3, &blob), &send, &mut test)?;
        let sent = writes.take();
        assert!(matches!(&sent[0][..], [5, SYSTEM, _, 1, 0]));
        assert!(matches!(&sent[1][..], [10, SYSTEM, _, 3, 0, 1, 20]));
        let route = Route {
            id: 1,
            index: 0,
            transmit: &send,
        };
        let ep = client.endpoints.get_mut(&0).unwrap();
        let now = Instant::now();
        assert!(ep.accessory_command(&route, "reset", now).is_err());
        ep.protected = true;
        ep.start_request = None;
        ep.accessory_command(&route, "full-power", now)?;
        ep.accessory_command(&route, "reset", now)?;
        let sent = writes.take();
        assert!(matches!(&sent[0][..], [5, SYSTEM, _, 1, 3]));
        assert!(matches!(&sent[1][..], [5, SYSTEM, _, 1, 7]));
        let identity = ep.identity;
        for i in 1..=3 {
            let child = client.endpoints.entry(i).or_default();
            child.identity = identity;
            child.detached = i == 2;
        }
        let packet = client.power_off().unwrap();
        assert!(matches!(
            &packet[..],
            [
                5,
                SYSTEM,
                _,
                1,
                4,
                5,
                SYSTEM,
                _,
                1,
                1,
                5,
                0x21,
                1,
                1,
                1,
                5,
                0x23,
                1,
                1,
                1
            ]
        ));
        Ok(())
    }

    #[test]
    fn wheel_angle_and_connections_work_without_force_feedback() -> io::Result<()> {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let mut test = TriggerTest::new(false);
        let sent = RefCell::new(Vec::new());
        let send = |p: &[u8], _| {
            sent.borrow_mut().push(p.to_vec());
            Ok(())
        };
        let route = Route {
            id: 1,
            index: 0,
            transmit: &send,
        };
        let blob = metadata::class_example(
            "Microsoft.Xbox.Input.Wheel",
            &[],
            &[],
            &[(0x20, 17, 16), (0x21, 11, 16), (10, 3, 8)],
        );
        client.receive(
            1,
            &crate::session::tests::hello(0, 1, 2, [1, 0, 0, 0]),
            &send,
            &mut test,
        )?;
        client.endpoints.get_mut(&0).unwrap().record_input = true;
        client.receive(1, &gip::packet(4, SYSTEM, 2, &blob), &send, &mut test)?;
        let config = [12, 8, 8, 8, 8, 0x0e, 1, 0x84, 3, 0, 0x48];
        client.receive(1, &gip::packet(0x21, 0, 3, &config), &send, &mut test)?;
        let ep = client.endpoints.get_mut(&0).unwrap();
        let now = Instant::now();
        sent.take();
        for cmd in ["angle 269", "angle 901", "angle -1", "angle 1234"] {
            assert!(ep.accessory_command(&route, cmd, now).is_err());
        }
        ep.accessory_command(&route, "angle 540", now)?;
        assert_eq!(sent.take(), [gip::packet(10, 0, 2, &[1, 0x1c, 2])]);
        let mut data = [0; 17];
        data[11..].copy_from_slice(&[0x66, 1, 0x10, 2, 80, 0xd8]);
        client.receive(1, &gip::packet(32, 0, 4, &data), &send, &mut test)?;
        let ep = client.endpoints.get_mut(&0).unwrap();
        let report = ep.accessory_command(&route, "wheel", now)?;
        assert!(report.contains("angle=528 power=80 shifter=true shifter_type=3 max_gear=6"));
        assert!(
            report.contains("throttle=true brake=true clutch=false handbrake=true powered=true")
        );
        let mut fixed = config;
        fixed[10] = 0x80;
        assert!(
            crate::accessory::WheelInfo::new(&fixed, false)
                .angle("540", false)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn arcade_discovery_is_optional_indexed_and_does_not_delay_input() -> io::Result<()> {
        for (advertised, size) in [(false, 22), (true, 22), (true, 16), (true, 26)] {
            let mut client = Client::new([2; 6], Link::Encrypted);
            let mut test = TriggerTest::new(false);
            let sent = RefCell::new(Vec::new());
            let send = |p: &[u8], _| {
                sent.borrow_mut().push(p.to_vec());
                Ok(())
            };
            let route = Route {
                id: 1,
                index: 0,
                transmit: &send,
            };
            let mut messages = vec![(0x20, size, 16), (0x21, 4, 16), (10, 1, 8)];
            if advertised {
                messages.push((0x22, 18, 16));
            }
            let blob =
                metadata::class_example("Windows.Xbox.Input.ArcadeStick", &[], &[], &messages);
            client.receive(
                1,
                &crate::session::tests::hello(0, 1, 2, [1, 0, 0, 0]),
                &send,
                &mut test,
            )?;
            client.endpoints.get_mut(&0).unwrap().record_input = true;
            client.receive(1, &gip::packet(4, SYSTEM, 2, &blob), &send, &mut test)?;
            sent.take();
            client.receive(1, &gip::packet(0x21, 0, 3, &[3, 0, 0, 0]), &send, &mut test)?;
            assert_eq!(
                sent.take().contains(&gip::packet(10, 0, 2, &[0x22])),
                advertised
            );
            let mut body = vec![0; usize::from(size)];
            body[0] = 0x10;
            if size >= 22 {
                body[18] = 1;
            }
            client.receive(1, &gip::packet(32, 0, 4, &body), &send, &mut test)?;
            assert!(client.input_ready());
            let events = client
                .endpoints
                .get_mut(&0)
                .unwrap()
                .pad
                .as_mut()
                .unwrap()
                .take_events();
            assert!(events.contains(&*evdev::KeyEvent::new(evdev::KeyCode::BTN_SOUTH, 1)));
            assert_eq!(
                events.contains(&*evdev::KeyEvent::new(
                    evdev::KeyCode::BTN_TRIGGER_HAPPY1,
                    1
                )),
                size >= 22
            );
            let mut combined = Vec::new();
            for (index, nav, len) in [
                (1, 4, 18),
                (2, 3, 17),
                (3, 2, 18),
                (0, 2, 18),
                (1, 3, 18),
                (2, 15, 18),
            ] {
                let mut data = [0; 18];
                data[..2].copy_from_slice(&[index, nav << 4]);
                combined.extend(gip::packet(0x22, 0, index + 5, &data[..len]));
            }
            client.receive(1, &combined, &send, &mut test)?;
            let result = client.endpoints.get_mut(&0).unwrap().accessory_command(
                &route,
                "buttons",
                Instant::now(),
            );
            if advertised {
                assert_eq!(result?, "0=menu 1=accept 2=unknown");
            } else {
                assert!(result.is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn vendor_messages_get_independent_sequences_and_acknowledgements() -> io::Result<()> {
        let blob = metadata::example(
            "Windows.Xbox.Input.Gamepad",
            &[],
            &[],
            &[(0x20, 18, 0x16), (9, 9, 0x0e)],
            (1, 0),
            &[],
        );
        let (profile, messages) = metadata::parse(&blob, (1, 2), (1, 0)).unwrap();
        let mut client = Client::new([2; 6], Link::Encrypted);
        let ep = client.endpoints.entry(0).or_default();
        ep.messages = messages;
        ep.protected = true;
        ep.pad = Some(crate::gamepad::Pad::recording(profile));
        let writes = RefCell::new(Vec::new());
        let send = |bytes: &[u8], _| {
            writes.borrow_mut().push(bytes.to_vec());
            Ok(())
        };
        let route = Route {
            id: 1,
            index: 0,
            transmit: &send,
        };
        for _ in 0..2 {
            for (cmd, flags) in [
                (10, SYSTEM),
                (10, 0),
                (9, 0),
                (gip::EXTENDED, SYSTEM),
                (0x60, SYSTEM),
                (0x60, 0),
                (6, SYSTEM),
                (5, SYSTEM),
            ] {
                ep.send(&route, cmd, flags, &[0])?;
            }
        }
        let sent = writes.take();
        assert_eq!(
            sent.iter().map(|p| p[2]).collect::<Vec<_>>(),
            [1, 1, 1, 1, 1, 1, 1, 2, 3, 2, 2, 2, 2, 2, 2, 4]
        );
        assert_eq!(sent[2][1], gip::ACME);
        ep.vendor_sequences.insert(9, 255);
        assert_eq!(ep.next_sequence(9, 0), 1);
        let mut test = TriggerTest::new(false);
        let mut body = vec![0; 14];
        let mut vendor = Vendor::default();
        let mut unsequenced = *ep.messages.upstream(0x20).unwrap();
        unsequenced.sequenced = false;
        vendor.observe(&profile, &unsequenced, 1, &body);
        assert!(vendor.0[&0x20].bytes.is_empty());
        body.extend([0xaa, 0xbb]);
        for seq in [255, 1, 1, 3] {
            client.receive(1, &gip::packet(0x20, 0, seq, &body), &send, &mut test)?;
        }
        assert_eq!(client.rx_stats.report_count(), 3);
        let acks = writes.take();
        assert_eq!(acks.len(), 4);
        assert!(
            acks.iter()
                .all(|p| matches!(&p[..], [1, SYSTEM, _, 9, 0, 0x20, 0, 16, 0, 0, 0, 0, 0]))
        );
        let ep = client.endpoints.get_mut(&0).unwrap();
        assert_eq!(
            ep.accessory_command(&route, "vendor 20", Instant::now())?,
            "sequence=3 discontinuities=1 data=aabb"
        );
        Ok(())
    }

    #[test]
    fn reliable_reports_allow_sequence_reuse_and_fragment_flow_control() -> io::Result<()> {
        let blob = metadata::class_example(
            "Windows.Xbox.Input.Gamepad",
            &[],
            &[],
            &[(0x20, 14, 0x12), (0x31, 16, 0x12)],
        );
        let (profile, messages) = metadata::parse(&blob, (1, 2), (1, 0)).unwrap();
        let mut client = Client::new([2; 6], Link::Encrypted);
        let ep = client.endpoints.entry(0).or_default();
        ep.messages = messages;
        ep.pad = Some(crate::gamepad::Pad::recording(profile));
        let mut test = TriggerTest::new(false);
        let writes = RefCell::new(Vec::new());
        let send = |p: &[u8], _| {
            writes.borrow_mut().push(p.to_vec());
            Ok(())
        };
        for (value, seq, state) in [(1, 4, 16), (2, 5, 0), (3, 4, 16)] {
            assert!(client.fresh(Some(crate::wire::PacketNumber { tid: 0, value })));
            let mut body = [0; 14];
            body[0] = state;
            client.receive(1, &gip::packet(0x20, 0, seq, &body), &send, &mut test)?;
        }
        assert_eq!(client.rx_stats.report_count(), 3);
        assert_eq!(writes.take().len(), 3);
        for frame in [
            &[0x31, 0xc0, 6, 1, 4, 1][..],
            &[0x31, 0x80, 6, 1, 1, 2],
            &[0x31, 0x90, 6, 1, 2, 3],
            &[0x31, 0x80, 6, 1, 3, 4],
            &[0x31, 0x80, 6, 0, 4],
        ] {
            client.receive(1, frame, &send, &mut test)?;
        }
        // First, requested and final data only.
        assert_eq!(
            writes.take().iter().map(|p| p[7]).collect::<Vec<_>>(),
            [1, 3, 4]
        );
        Ok(())
    }

    #[test]
    fn vendor_data_excludes_function_maps_and_tracks_device_ticks() {
        let blob = metadata::series_example((5, 9), true);
        let (profile, messages) = metadata::parse(&blob, (1, 2), (5, 9)).unwrap();
        let mut vendor = Vendor::default();
        let mut main = [0; 44];
        main[14..18].fill(2);
        main[18] = 1;
        for (seq, ticks) in [(1, u64::MAX), (2, 7)] {
            main[36..].copy_from_slice(&ticks.to_le_bytes());
            vendor.observe(&profile, messages.upstream(32).unwrap(), seq, &main);
        }
        assert_eq!(
            vendor.info(&messages, &["0x20"]).unwrap(),
            "sequence=2 discontinuities=0 data=02020202 dli_ticks=7 delta_ticks=8"
        );
        vendor.observe(&profile, messages.upstream(32).unwrap(), 3, &main[..40]);
        assert!(vendor.0[&32].bytes.is_empty());

        let mut overflow = *messages.upstream(32).unwrap();
        overflow.command = 0x26;
        overflow.maximum = 20;
        let profile = metadata::Profile {
            overflow_share: true,
            overflow_max: 20,
            ..profile
        };
        let mut data = [0; 21];
        data[..3].copy_from_slice(&[7, 8, 1]);
        vendor.observe(&profile, &overflow, 1, &data[..20]);
        vendor.observe(&profile, &overflow, 2, &data);
        vendor.observe(&profile, &overflow, 3, &data[..17]);
        assert_eq!(vendor.0[&0x26].bytes, [7, 8]);
        assert_eq!(vendor.0[&0x26].sequence, 1);
    }

    #[test]
    fn dli_without_share_keeps_short_input_and_never_borrows_control_bytes() {
        let blob = metadata::series_example((5, 9), true);
        let (mut profile, messages) = metadata::parse(&blob, (1, 2), (5, 9)).unwrap();
        profile.share = false;
        profile.input_max = 24;
        let mut vendor = Vendor::default();
        let message = messages.upstream(32).unwrap();
        let mut body = [0u8; 24];
        body[0] = 16;
        body[14..16].copy_from_slice(&[3, 4]);
        body[16..].copy_from_slice(&123u64.to_le_bytes());
        for (seq, len) in [(1, 14), (2, 21), (3, 24), (4, 14)] {
            assert!(crate::gamepad::report(profile, 32, &body[..len]).is_some());
            vendor.observe(&profile, message, seq, &body[..len]);
            let sample = &vendor.0[&32];
            let end = if len == 24 { 16 } else { len };
            assert_eq!(sample.bytes, body[14..end]);
            assert_eq!(sample.timestamp, (len == 24).then_some(123));
            assert!(sample.delta.is_none());
        }
    }

    #[test]
    fn extended_queries_require_advertisement_and_keep_identifiers_private() -> io::Result<()> {
        let now = Instant::now();
        let writes = RefCell::new(Vec::new());
        let send = |p: &[u8], delivery: gip::Delivery| {
            delivery.submitted(now);
            writes.borrow_mut().push(p.to_vec());
            Ok(())
        };
        let route = Route {
            id: 1,
            index: 0,
            transmit: &send,
        };
        let mut ep = Endpoint::default();
        assert!(reply(query(&mut ep, &route, "serial", now)).starts_with("ERR "));
        ep.protected = true;
        assert!(reply(query(&mut ep, &route, "capabilities", now)).starts_with("ERR "));
        ep.extended.advertised = true;
        assert!(reply(query(&mut ep, &route, "serial", now)).starts_with("ERR "));
        assert!(writes.borrow().is_empty());

        let caps = query(&mut ep, &route, "capabilities", now);
        let mut map = [0; 34];
        map[2] = 0x11;
        map[33] = 0x80;
        let mut test = TriggerTest::new(false);
        let receive = |ep: &mut Endpoint, bytes: &[u8], test: &mut TriggerTest| {
            let packet = gip::packet(gip::EXTENDED, SYSTEM, 87, bytes);
            ep.receive(
                &route,
                Frame::decode(&packet).unwrap().0,
                None,
                false,
                test,
                &mut Default::default(),
            )
        };
        receive(&mut ep, &map, &mut test)?;
        let summary = reply(caps);
        assert!(summary.contains("80 telemetry=false serial=true"));
        assert_eq!(summary, reply(query(&mut ep, &route, "capabilities", now)));
        assert!(reply(query(&mut ep, &route, "telemetry", now)).contains("not advertised"));
        let serial = query(&mut ep, &route, "serial", now);
        assert!(reply(query(&mut ep, &route, "serial", now)).contains("pending"));
        receive(&mut ep, &[1, 0], &mut test)?;
        receive(&mut ep, &[4, 0, 1], &mut test)?;
        receive(
            &mut ep,
            &[4, 0]
                .into_iter()
                .chain(*b"0123456789AB")
                .collect::<Vec<_>>(),
            &mut test,
        )?;
        assert_eq!(reply(serial), "OK 0123456789AB");
        assert_eq!(
            *writes.borrow(),
            [
                gip::packet(0x1e, SYSTEM, 1, &[0]),
                gip::packet(0x1e, SYSTEM, 2, &[4])
            ]
        );
        let denied = query(&mut ep, &route, "serial", now);
        receive(&mut ep, &[4, 3, 1], &mut test)?;
        receive(&mut ep, &[4, 3], &mut test)?;
        assert_eq!(reply(denied), "ERR access denied");
        let binary = query(&mut ep, &route, "serial", now);
        let mut response = [0x1b; 35];
        response[..2].copy_from_slice(&[4, 0]);
        receive(&mut ep, &response, &mut test)?;
        receive(&mut ep, &response[..34], &mut test)?;
        assert_eq!(reply(binary), format!("OK 0x{}", "1b".repeat(32)));
        let timeout = query(&mut ep, &route, "serial", now);
        ep.extended
            .expire(now + Duration::from_millis(300), &mut ep.rx);
        assert!(reply(timeout).contains("timed out"));
        assert!(ep.retirement.is_none() && ep.request.is_none());
        Ok(())
    }

    #[test]
    fn telemetry_progress_resets_only_the_idle_deadline() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        let send = |_: &[u8], delivery: gip::Delivery| {
            delivery.submitted(now);
            Ok(())
        };
        let route = Route {
            id: 1,
            index: 0,
            transmit: &send,
        };
        let mut ep = Endpoint {
            protected: true,
            ..Default::default()
        };
        ep.extended.advertised = true;
        ep.extended.capabilities = Some([3; 32]);
        let next = |ep: &mut Endpoint, packet: &[u8], ms| {
            let (frame, _) = Frame::decode(packet).unwrap();
            ep.extended.expire(at(ms), &mut ep.rx);
            assert!(ep.extended.accept_fragment(frame));
            if let Some(data) = ep.rx.receive(frame, at(ms)).message {
                ep.extended.receive(frame, &data);
            }
        };
        let first = [0x1e, 0xf0, 7, 2, 62, 1, 0];
        let middle = [vec![0x1e, 0xb0, 7, 30, 2], vec![0; 30]].concat();
        let last = [vec![0x1e, 0xb0, 7, 30, 32], vec![0; 30]].concat();
        let result = query(&mut ep, &route, "telemetry", now);
        next(&mut ep, &first, 250);
        next(&mut ep, &middle, 950);
        next(&mut ep, &last, 1650);
        next(&mut ep, &[0x1e, 0xa0, 7, 0, 62], 1700);
        assert!(reply(result).contains("10 records"));

        let result = query(&mut ep, &route, "telemetry", now);
        next(&mut ep, &first, 250);
        next(&mut ep, &first, 990);
        ep.extended.expire(at(1250), &mut ep.rx);
        assert!(reply(result).contains("timed out"));
        assert!(ep.rx.extended_deadline(7).is_none());

        let result = query(&mut ep, &route, "telemetry", now);
        next(&mut ep, &first, 250);
        for offset in 2..=34 {
            next(
                &mut ep,
                &[0x1e, 0xb0, 7, 1, offset, 0],
                250 + (u64::from(offset) - 1) * 900,
            );
        }
        ep.extended.expire(now + gip::TELEMETRY_LIMIT, &mut ep.rx);
        assert!(reply(result).contains("timed out"));
    }

    #[test]
    fn telemetry_accepts_complete_records_only_and_reassembles_large_replies() -> io::Result<()> {
        let mut client = Client::new([2; 6], Link::Encrypted);
        let ep = client.endpoints.entry(0).or_default();
        ep.protected = true;
        ep.extended.advertised = true;
        ep.extended.capabilities = Some([3; 32]);
        let mut test = TriggerTest::new(false);
        let packets = RefCell::new(Vec::new());
        let send = |p: &[u8], delivery: gip::Delivery| {
            delivery.submitted(Instant::now());
            packets.borrow_mut().push(p.to_vec());
            Ok(())
        };
        let route = Route {
            id: 1,
            index: 0,
            transmit: &send,
        };
        let request = |client: &mut Client| {
            query(
                client.endpoints.get_mut(&0).unwrap(),
                &route,
                "telemetry",
                Instant::now(),
            )
        };

        // An unsolicited transfer must not claim the reassembly buffer.
        let first = [0x1e, 0xf0, 5, 2, 62, 1, 0];
        client.receive(1, &first, &send, &mut test)?;
        assert!(packets.borrow().is_empty());

        let empty = request(&mut client);
        client.receive(
            1,
            &gip::packet(0x1e, SYSTEM, 1, &[1, 0, 0]),
            &send,
            &mut test,
        )?;
        client.receive(
            1,
            &gip::packet(0x1e, SYSTEM | 1, 2, &[1, 0]),
            &send,
            &mut test,
        )?;
        assert!(client.endpoints[&0].extended.pending.is_some());
        client.receive(1, &gip::packet(0x1e, SYSTEM, 3, &[1, 0]), &send, &mut test)?;
        assert_eq!(reply(empty), "DATA 9\n0 records");

        let large = request(&mut client);
        let mut body = vec![1, 0];
        body.extend([0x34, 0x12, 0x78, 0x56, 0x34, 0x12].repeat(10));
        client.receive(1, &gip::packet(0x1e, SYSTEM, 4, &body), &send, &mut test)?;
        client.receive(
            1,
            &[&[0x1e, 0xf0, 5, 48, 62][..], &body[..48]].concat(),
            &send,
            &mut test,
        )?;
        // Neither another sequence's first fragment nor an old short
        // response can replace a transfer in progress.
        client.receive(1, &[0x1e, 0xf0, 6, 2, 62, 1, 0], &send, &mut test)?;
        client.receive(1, &gip::packet(0x1e, SYSTEM, 4, &[1, 0]), &send, &mut test)?;
        client.receive(
            1,
            &[&[0x1e, 0xb0, 5, 14, 48][..], &body[48..]].concat(),
            &send,
            &mut test,
        )?;
        assert!(client.endpoints[&0].extended.pending.is_some());
        client.receive(1, &[0x1e, 0xa0, 5, 0, 62], &send, &mut test)?;
        assert_eq!(
            reply(large),
            format!("DATA 160\n10 records{}", "\n1234=305419896".repeat(10))
        );
        assert_eq!(packets.borrow().iter().filter(|p| p[0] == 1).count(), 2);
        assert_eq!(client.rx_stats.report_count(), 0);

        let interrupted = request(&mut client);
        client.receive(1, &first, &send, &mut test)?;
        let ep = client.endpoints.get_mut(&0).unwrap();
        let deadline = ep.rx.extended_deadline(5).unwrap();
        ep.extended.expire(deadline, &mut ep.rx);
        assert!(reply(interrupted).contains("timed out"));
        assert!(matches!(ep.rx.tick(deadline, None), gip::ReceiveTick::Idle));
        packets.take();
        client.receive(1, &[0x1e, 0xb0, 5, 1, 2, 0], &send, &mut test)?;
        assert!(packets.borrow().is_empty());
        Ok(())
    }
}
