// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use crate::{radio::handoff::Beacon, wire};

// Same layout as firmware/wake/usb.h. Build a synthetic association on
// the host using Xax's normal wire format. Handoff uses the actual public
// beacon. No saved controller addresses or credentials are copied.
#[repr(C)]
pub(super) struct Sample {
    pub(super) radio: Beacon,
    pub(super) policy: [u8; 62],
    pub(super) rx: [u8; 70],
}
const _: () = assert!(size_of::<Sample>() == 228);

#[cfg(xax_wake_lab)]
unsafe extern "C" {
    fn xax_test_usb(input: &mut Sample);
    fn xax_wake_selftest(input: &Sample) -> u32;
}

impl Sample {
    #[cfg(xax_wake_lab)]
    pub(super) fn new() -> Self {
        let mac = wire::tests::AP;
        let beacon = wire::beacon_frame(mac, 44, false);
        let mut slot = [0; 84];
        slot[..20].copy_from_slice(&wire::txwi(255, 62, true));
        slot[20..76].copy_from_slice(&beacon);
        slot[76..82].copy_from_slice(&[5, 4, 0, 1, 0, 0]);
        Self::from_beacon(Beacon {
            mac_ctrl: 12,
            bypass: 0xff7f,
            beacon_time: 0x1f0640,
            slot,
        })
    }

    pub(super) fn from_beacon(radio: Beacon) -> Self {
        let peer = [2, 9, 8, 7, 6, 1];
        let mut policy = [0; 62];
        policy[..56].copy_from_slice(&radio.slot[20..76]);
        policy[56..].copy_from_slice(&peer);
        let mut rx = [0; 70];
        rx[4] = 1;
        rx[6] = 38;
        let ap = policy[10..16].try_into().unwrap();
        rx[32..].copy_from_slice(&wire::frame(0, peer, ap, &[0; 14]));
        rx[32 + 16..32 + 22].copy_from_slice(&policy[16..22]);
        Self { radio, policy, rx }
    }

    #[cfg(xax_wake_lab)]
    pub(super) fn check(&self) -> u32 {
        // SAFETY: matching repr(C) layout, initialized arrays, no retained pointers.
        unsafe { xax_wake_selftest(self) }
    }
}

#[cfg(xax_wake_lab)]
#[test]
fn listener_and_usb_suspend_on_the_same_fixture() {
    let mut sample = Sample::new();
    assert_eq!(sample.check(), 0);
    // SAFETY: the simulation owns this fixture during the call. It links
    // the same C sources as the receiver, with register access mocked.
    unsafe { xax_test_usb(&mut sample) };
    assert_eq!(sample.check(), 0);
    sample.rx[32 + 10] ^= 2;
    assert_eq!(sample.check(), 5);
    sample.radio.slot[20 + 46] = 1;
    assert_eq!(sample.check(), 3);
    sample.policy[46] = 1;
    assert_eq!(sample.check(), 1);
}
