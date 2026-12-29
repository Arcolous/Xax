// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! MT76 USB descriptors and Xbox management frames. The Windows USB replay tests
//! exercise association and protected controller traffic.

pub type Mac = [u8; 6];
const WLAN_HEADER: usize = 24;
// Xbox-specific payloads from the Windows adapter captures.
pub const PAIR_RESPONSE: [u8; 11] = [0x70, 2, 0, 0x45, 0x55, 1, 15, 0x8f, 255, 0x87, 31];
pub const ASSOC_RESPONSE: [u8; 14] = [0, 0, 16, 1, 0, 15, 0, 0, 0, 0, 0, 0, 0, 0];
pub const ENCRYPT_CONFIRM: [u8; 4] = [0x70, 0x10, 0, 0];

pub fn txwi(client: u8, length: usize, beacon: bool) -> [u8; 20] {
    let mut descriptor = [0; 20];
    // OFDM, with hardware timestamp/sequence for beacons and ACK for unicast.
    descriptor[..4]
        .copy_from_slice(&(0x2000_0000u32 | if beacon { 8 } else { 0xa0 }).to_le_bytes());
    descriptor[4] = if beacon { 2 } else { 1 };
    descriptor[5] = client;
    descriptor[6..8].copy_from_slice(&(length as u16).to_le_bytes());
    descriptor
}

pub fn header(control: u16, source: Mac, destination: Mac) -> [u8; WLAN_HEADER] {
    let mut header = [0; WLAN_HEADER];
    header[..2].copy_from_slice(&control.to_le_bytes());
    header[4..10].copy_from_slice(&destination);
    header[10..16].copy_from_slice(&source);
    header[16..22].copy_from_slice(&source); // BSSID of the access point
    header
}

pub fn frame(control: u16, source: Mac, destination: Mac, body: &[u8]) -> Vec<u8> {
    [header(control, source, destination).as_slice(), body].concat()
}

pub fn beacon_frame(mac: Mac, channel: u8, pairing: bool) -> Vec<u8> {
    // Timestamp, interval, capabilities, empty SSID and vendor information element.
    let mut fields = [0; 32];
    fields[8..10].copy_from_slice(&100u16.to_le_bytes());
    fields[10..12].copy_from_slice(&0xc631u16.to_le_bytes());
    fields[14..22].copy_from_slice(&[221, 16, 0, 0x50, 0xf2, 0x11, 1, 16]);
    fields[22..27].copy_from_slice(&[u8::from(pairing), 0xa5, 0x30, 0x99, channel]);
    frame(0x80, mac, [0xff; 6], &fields)
}

pub fn beacon(mac: Mac, channel: u8, pairing: bool) -> Vec<u8> {
    let packet = beacon_frame(mac, channel, pairing);
    [txwi(0, packet.len(), true).as_slice(), &packet].concat()
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub struct PacketNumber {
    pub tid: u8,
    pub value: u64,
}

#[derive(Debug, PartialEq)]
pub enum Event<'a> {
    Button,
    Lost(u8),
    Pair(Mac),
    Associate(Mac),
    Disassociate(u8, Mac),
    Encrypt(u8, Mac),
    Gip(u8, Mac, bool, &'a [u8], Option<i8>, Option<PacketNumber>),
}

pub fn decode(data: &[u8], mac: Mac) -> Option<Event<'_>> {
    let (descriptor, transfer) = data.split_first_chunk::<4>()?;
    let (message, _) = transfer.split_last_chunk::<4>()?;
    let port = (descriptor[3] >> 3) & 7;
    let event = descriptor[2] >> 4;
    if descriptor[2] & 15 == 1 {
        return None; // unsolicited command response
    }
    match (port, event) {
        (1, 4) => Some(Event::Button),
        (1, 14) => Some(Event::Lost(*message.first()?)),
        (1, 12) | (0, _) => receive_wlan(message, mac),
        _ => None,
    }
}

fn receive_wlan(message: &[u8], local: Mac) -> Option<Event<'_>> {
    let (rx, packet) = message.split_first_chunk::<32>()?;
    let header = packet.first_chunk::<WLAN_HEADER>()?;
    if rx[1] & 7 != 0 || header[4..10] != local {
        return None;
    }
    let sender: Mac = header[10..16].try_into().ok()?;
    if sender == [0; 6] || sender[0] & 1 != 0 {
        return None;
    }
    let subtype = header[0] & 0xfc;
    let header_size = WLAN_HEADER + if subtype == 0x88 { 2 } else { 0 };
    let mpdu_size = usize::from(u16::from_le_bytes([rx[6], rx[7]]) & 0x3fff);
    let body_size = mpdu_size.checked_sub(header_size)?;
    let padding = if rx[1] & 0x40 == 0 { 0 } else { 2 };
    let body = packet.get(header_size + padding..)?.get(..body_size)?;
    let client = rx[4];
    match (subtype, body) {
        (0x00, _) => Some(Event::Associate(sender)),
        (0xa0, _) => Some(Event::Disassociate(client, sender)),
        (0x70, [0x70, 1, ..]) => Some(Event::Pair(sender)),
        (0x70, body) if body == ENCRYPT_CONFIRM => Some(Event::Encrypt(client, sender)),
        (0x88, _) => {
            let protected = header[1] & 0x40 != 0;
            if protected && rx[2] & 1 == 0 {
                return None;
            }
            // MT_RXINFO_RSSI (bit 13) marks a valid RXWI sample. The first
            // two signed bytes are receive chains. Ignore missing readings
            // (0, 0xff), the signed minimum and nonnegative values.
            let signal = if rx[1] & 0x20 != 0 {
                [rx[12] as i8, rx[13] as i8]
                    .into_iter()
                    .filter(|v| (-127..=-2).contains(v))
                    .max()
            } else {
                None
            };
            // MT_RXINFO_PN_LEN counts 32-bit words between the padded
            // QoS header and the plaintext. Only CCMP is configured.
            let (pn, body) = match ((rx[2] >> 3) & 7, protected) {
                (0, _) => (None, body),
                (2, true) => {
                    let ([lo, hi, 0, 0x20, c, d, e, f], payload) = body.split_first_chunk::<8>()?
                    else {
                        return None;
                    };
                    let value = u64::from_le_bytes([*lo, *hi, *c, *d, *e, *f, 0, 0]);
                    (
                        Some(PacketNumber {
                            tid: packet[24] & 15,
                            value,
                        }),
                        payload,
                    )
                }
                _ => return None,
            };
            Some(Event::Gip(client, sender, protected, body, signal, pn))
        }
        _ => None,
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) const AP: Mac = [0x62, 0x45, 0xbd, 1, 2, 3];
    pub(crate) fn incoming(slot: u8, src: Mac, kind: u16, payload: &[u8], padded: bool) -> Vec<u8> {
        let qos = kind & 255 == 0x88;
        let mut f = frame(kind, src, AP, &[]);
        if qos {
            f.extend([0; 2]);
        }
        let len = f.len() + payload.len();
        if padded {
            f.extend([0; 2])
        }
        f.extend(payload);
        let mut msg = vec![0; 36];
        msg[4..8].copy_from_slice(&(if padded { 1u32 << 14 } else { 0 }).to_le_bytes());
        msg[8] = slot;
        msg[10..12].copy_from_slice(&(len as u16).to_le_bytes());
        msg.extend(f);
        msg.extend([0; 4]);
        msg
    }
    #[test]
    fn buttons_loss_and_pair_request() {
        assert_eq!(
            decode(&[0, 0, 0x40, 8, 0, 0, 0, 0], AP),
            Some(Event::Button)
        );
        assert_eq!(
            decode(&[0, 0, 0xe0, 8, 2, 0, 0, 0, 0], AP),
            Some(Event::Lost(2))
        );
        let src = [2; 6];
        let pair = incoming(0, src, 0x70, &[0x70, 1], false);
        assert_eq!(decode(&pair, AP), Some(Event::Pair(src)));
        assert_eq!(decode(&pair, [0; 6]), None);
        assert_eq!(decode(&incoming(0, [255; 6], 0, &[], false), AP), None);
    }

    #[test]
    fn encryption_confirmation_requires_the_complete_management_payload() {
        let peer = [2; 6];
        for padded in [false, true] {
            let receive = |payload: &[u8]| matches!(decode(&incoming(1, peer, 0x70, payload, padded), AP), Some(Event::Encrypt(1, mac)) if mac == peer);
            assert!(receive(&[0x70, 0x10, 0, 0]));
            for other in [
                &[0x70, 0x10][..],
                &[0x70, 0x10, 0],
                &[0x70, 0x10, 1, 0],
                &[0x70, 0x10, 0, 1],
                &[0x70, 0x10, 0, 0, 0],
            ] {
                assert!(!receive(other));
            }
        }
    }
    #[test]
    fn replay_two_clients_with_and_without_padding() {
        use evdev::{EventType, KeyCode};
        for (id, mac, padded, buttons, key) in [
            (1, [2; 6], true, 0x10, KeyCode::BTN_SOUTH),
            (2, [4; 6], false, 0x20, KeyCode::BTN_EAST),
        ] {
            let mut gip = vec![0x20, 0, 1, 14, buttons, 0];
            gip.resize(18, 0);
            let raw = incoming(id, mac, 0x0188, &gip, padded);
            let Some(Event::Gip(slot, src, false, data, _, _)) = decode(&raw, AP) else {
                panic!("missing QoS frame")
            };
            assert_eq!((slot, src), (id, mac));
            let (packet, rest) = crate::gip::Frame::decode(data).unwrap();
            assert!(rest.is_empty());
            let events = crate::gamepad::report(
                crate::metadata::profile(&crate::metadata::SAMPLE, (0, 0), (1, 0)).unwrap(),
                packet.command,
                packet.payload,
            )
            .unwrap();
            assert!(
                events.iter().any(|e| e.event_type() == EventType::KEY
                    && e.code() == key.0
                    && e.value() == 1)
            );
            for n in 0..raw.len() {
                assert!(decode(&raw[..n], AP).is_none());
            }
        }
    }
    #[test]
    fn rssi_uses_only_valid_receive_chains() {
        let mut raw = incoming(1, [2; 6], 0x88, &[3, 0x20, 1, 1, 0x87], true);
        // RXINFO and chain bytes from the slim adapter's Windows announcement.
        raw[4..8].copy_from_slice(&[0x92, 0x60, 2, 0]);
        for (chains, expected) in [
            ([0xc2, 0xcd, 0xbb, 2], Some(-51)),
            ([0xc7, 0xff, 0xfe, 0xfe], Some(-57)),
            ([0, 0x80, 0xbb, 2], None),
        ] {
            raw[16..20].copy_from_slice(&chains);
            let Some(Event::Gip(_, _, _, _, signal, _)) = decode(&raw, AP) else {
                panic!("missing frame")
            };
            assert_eq!(signal, expected);
        }
    }

    #[test]
    fn ccmp_header_is_validated_and_removed_before_gip() {
        for padded in [false, true] {
            let mut body = vec![1, 2, 0, 0x20, 3, 4, 5, 6];
            body.extend([7, 0x20, 5, 0]);
            let mut raw = incoming(1, [2; 6], 0x4188, &body, padded);
            raw[6] = 1 | (2 << 3);
            raw[60] = 3;
            assert_eq!(
                decode(&raw, AP),
                Some(Event::Gip(
                    1,
                    [2; 6],
                    true,
                    &body[8..],
                    None,
                    Some(PacketNumber {
                        tid: 3,
                        value: 0x0605_0403_0201
                    })
                ))
            );
            raw[62 + usize::from(padded) * 2 + 3] = 0;
            assert!(decode(&raw, AP).is_none());
            raw[6] = 1 | (1 << 3);
            assert!(decode(&raw, AP).is_none());
            let mut short = incoming(1, [2; 6], 0x4188, &body[..7], padded);
            short[6] = 1 | (2 << 3);
            assert!(decode(&short, AP).is_none());
        }
    }

    #[test]
    fn protected_input_requires_hardware_decryption_and_integrity() {
        let mac = [2; 6];
        let mut protected = incoming(1, mac, 0x4188, &[0x20, 0, 1, 0], true);
        assert!(decode(&protected, AP).is_none());
        protected[6] |= 1; // MT_RXINFO_DECRYPT
        assert!(matches!(
            decode(&protected, AP),
            Some(Event::Gip(1, _, true, _, _, _))
        ));
        for flag in [1, 2, 4] {
            let mut failed = protected.clone();
            failed[5] |= flag;
            assert!(decode(&failed, AP).is_none());
        }
    }

    #[test]
    fn gip_bounds_and_concatenation() {
        let buf = [7, 0x30, 1, 2, 1, 0x5b, 3, 0x20, 15, 4, 0x85, 0, 0, 0];
        let (guide, rest) = crate::gip::Frame::decode(&buf).unwrap();
        assert_eq!(guide.payload, &[1, 0x5b]);
        assert_eq!(
            crate::gip::Frame::decode(rest).unwrap().0.payload,
            &[0x85, 0, 0, 0]
        );
        for bad in [
            &[0x20, 0, 1, 18, 0][..],
            &[0x20, 0, 1, 0x80],
            &[4, 0xc0, 2, 1, 0],
        ] {
            assert!(crate::gip::Frame::decode(bad).is_none())
        }
    }
    #[test]
    fn beacon_advertises_pairing_and_channel() {
        let off = beacon(AP, 36, false);
        let on = beacon(AP, 36, true);
        assert_eq!(off.len(), 76);
        assert_eq!(u16::from_le_bytes([on[6], on[7]]), 56);
        assert_eq!(&on[64..71], &[1, 0x10, 1, 0xa5, 0x30, 0x99, 36]);
        assert_eq!(off[66], 0);
        assert_eq!(&on[24..30], &[255; 6]);
    }
}
