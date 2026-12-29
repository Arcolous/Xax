// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Preserve the same device, configuration, BOS, language and serial
//! that Linux read on enumeration. No alternate USB identities.
use super::*;

pub(in crate::radio) struct Descriptors([u8; 124]);

// Pin the complete high-speed layout for each product. The PID is part
// of the fingerprint and must survive Linux's reset unchanged.
const ORIGINAL: &str = "80c5cc9e280a40440db78e709273beac507050cd995357a45c7e1ef3ae7cc5fb";
const SLIM: &str = "b8929705b0b031aeb3fed12611308aba5c5fcf537884664751a98bf0660684b7";

impl Descriptors {
    pub(in crate::radio) fn read(adapter: &crate::usb::Adapter) -> io::Result<Self> {
        let device = adapter.sysfs();
        let mut layout = fs::read(device.join("descriptors"))?;
        layout.extend(fs::read(device.join("bos_descriptors"))?);
        let serial = fs::read_to_string(device.join("serial"))?;
        Self::from_cached(&adapter.pid, &layout, serial.trim())
    }

    pub(in crate::radio) fn from_cached(
        pid: &str,
        layout: &[u8],
        serial: &str,
    ) -> io::Result<Self> {
        let expected = match pid {
            "02e6" => ORIGINAL,
            "02fe" => SLIM,
            _ => return Err(io::Error::other("unsupported receiver for native wake")),
        };
        if layout.len() != 104
            || crate::trust::fingerprint(layout) != expected
            || serial.len() != 6
            || !serial.bytes().all(|v| v.is_ascii_digit())
        {
            return Err(io::Error::other("unsupported receiver USB layout"));
        }
        let mut bytes = [0; 124];
        bytes[..104].copy_from_slice(layout);
        // One USB LANGID, then the original serial encoded as UTF-16LE.
        bytes[104..110].copy_from_slice(&[4, 3, 9, 4, 14, 3]);
        for (v, pair) in serial.bytes().zip(bytes[110..122].as_chunks_mut::<2>().0) {
            pair[0] = v;
        }
        Ok(Self(bytes))
    }

    pub(super) fn append(&self, data: &mut Vec<u8>) {
        data.extend(self.0);
    }

    pub(in crate::radio) fn verify(&self, bus: Port<'_>) -> io::Result<()> {
        let mut response = [0; 74];
        for (value, index, offset, len) in [
            (0x100, 0, 0, 8),
            (0x100, 0, 0, 18),
            (0x200, 0, 18, 9),
            (0x200, 0, 18, 74),
            (0xf00, 0, 92, 5),
            (0xf00, 0, 92, 12),
            (0x300, 0, 104, 4),
            (0x303, 0x409, 108, 14),
        ] {
            bus.0
                .control(0x80, 6, value, index, &mut response[..len])
                .map_err(|e| {
                    io::Error::other(format!("descriptor {value:04x} ({len} bytes): {e}"))
                })?;
            if response[..len] != self.0[offset..offset + len] {
                return Err(io::Error::other(format!(
                    "USB descriptor {value:04x} changed, skipping driver reset"
                )));
            }
        }
        wake_trace!("Verified original device, configuration, BOS and serial over USB.");
        Ok(())
    }
}

#[cfg(test)]
pub(in crate::radio) fn test_layout(product: u8) -> Vec<u8> {
    let mut layout = [
        18, 1, 1, 2, 0, 0, 0, 64, 0x5e, 4, product, 2, 0, 1, 1, 2, 3, 1, 9, 2, 74, 0, 1, 1, 2,
        0xa0, 250, 9, 4, 0, 0, 8, 255, 255, 255, 2,
    ]
    .to_vec();
    for ep in [0x84, 0x85, 8, 4, 5, 6, 7, 9] {
        layout.extend([7, 5, ep, 2, 0, 2, 0]);
    }
    layout.extend([5, 15, 12, 0, 1, 7, 16, 2, 30, 244, 0, 0]);
    layout
}

#[test]
fn wake_handoff_requires_exact_model_layout_and_serial() {
    for (pid, product) in [("02e6", 0xe6), ("02fe", 0xfe)] {
        let mut layout = test_layout(product);
        let d = Descriptors::from_cached(pid, &layout, "123456").unwrap();
        assert_eq!(&d.0[..104], &layout);
        assert_eq!(
            &d.0[108..122],
            &[14, 3, 49, 0, 50, 0, 51, 0, 52, 0, 53, 0, 54, 0]
        );
        for other in ["02fe", "02e6", "02f9", "091e"]
            .into_iter()
            .filter(|&p| p != pid)
        {
            assert!(Descriptors::from_cached(other, &layout, "123456").is_err());
        }
        for bad in ["", "00", "12345x", "0000000"] {
            assert!(Descriptors::from_cached(pid, &layout, bad).is_err());
        }
        for n in 0..104 {
            layout[n] ^= 1;
            assert!(Descriptors::from_cached(pid, &layout, "123456").is_err());
            layout[n] ^= 1;
        }
    }
}
