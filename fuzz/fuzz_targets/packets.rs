// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

#![no_main]
#![allow(dead_code)]

#[path = "../../src/gip.rs"]
mod gip;
#[path = "../../src/metadata.rs"]
mod metadata;
#[path = "../../src/wire.rs"]
mod wire;

use libfuzzer_sys::fuzz_target;
use std::time::Instant;

fuzz_target!(|bytes: &[u8]| {
    // Use the destination from the packet to reach the WLAN body parser.
    if let Some(mac) = bytes.get(40..46) {
        let _ = wire::decode(bytes, mac.try_into().unwrap());
    }
    let _ = metadata::parse(bytes, (0, 0), (1, 0));
    let mut rx = gip::Receiver::default();
    let mut remaining = bytes;
    let now = Instant::now();
    while let Some((frame, rest)) = gip::Frame::decode(remaining) {
        assert!(rest.len() < remaining.len());
        let wire_len = remaining.len() - rest.len();
        remaining = rest;
        if frame.valid_flags()
            && frame.valid_report(wire_len)
            && let Some(data) = rx.receive(frame, now).message
        {
            let _ = gip::Identity::parse(&data);
            let _ = metadata::parse(&data, (0, 0), (1, 0));
        }
    }
});
