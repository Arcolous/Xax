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
    let _ = metadata::profile(bytes, (0, 0), (1, 0));
    let mut rx = gip::Receiver::default();
    let mut remaining = bytes;
    let now = Instant::now();
    while let Some((frame, rest)) = gip::Frame::decode(remaining) {
        assert!(rest.len() < remaining.len());
        remaining = rest;
        if frame.valid_flags()
            && let Some(data) = rx.receive(frame, now).message
        {
            let _ = gip::Identity::parse(&data);
            let _ = metadata::profile(&data, (0, 0), (1, 0));
        }
    }
});
