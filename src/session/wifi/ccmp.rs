// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! CCMP-128 for unfragmented, three-address Xbox QoS data. The session
//! owns replay protection by traffic ID. Never expose unauthenticated bytes.
use crate::{security::LinkKey, wire::PacketNumber};
use openssl::{cipher::Cipher, cipher_ctx::CipherCtx};
use std::{cell::Cell, io};

pub(super) struct Key {
    key: LinkKey,
    next: Cell<u64>,
}

const LIMIT: u64 = 1 << 48;

// A diagnostic can report which check stopped the existing receive path.
// Never return a failed payload or log packet numbers or provider errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum OpenError {
    ShortHeader,
    ReservedByte,
    KeyControl,
    ShortTag,
    ZeroPacketNumber,
    EmptyPayload,
    ProviderSetup,
    VerificationFailed,
    UnexpectedLength,
}

impl From<openssl::error::ErrorStack> for OpenError {
    fn from(_: openssl::error::ErrorStack) -> Self {
        Self::ProviderSetup
    }
}

fn parameters(header: &[u8; 26], pn: u64) -> ([u8; 13], [u8; 24]) {
    // 802.11 CCMP masks retry, power management, more data, order, subtype
    // bits 4-6 and the sequence number. The OpenSSL API encodes AAD length.
    let tid = header[24] & 15;
    let mut aad = [0; 24];
    aad[0] = header[0] & 0x8f;
    aad[1] = header[1] & 0x47;
    aad[2..20].copy_from_slice(&header[4..22]);
    aad[20] = header[22] & 15;
    aad[22] = tid;
    let mut nonce = [0; 13];
    nonce[0] = tid;
    nonce[1..7].copy_from_slice(&header[10..16]);
    nonce[7..].copy_from_slice(&pn.to_be_bytes()[2..]);
    (nonce, aad)
}

impl Key {
    pub fn new(key: &[u8; 16], pn: u64) -> io::Result<Self> {
        if !(1..LIMIT).contains(&pn) {
            return Err(io::Error::other("invalid initial CCMP packet number"));
        }
        Ok(Self {
            key: LinkKey::new(*key),
            next: Cell::new(pn),
        })
    }

    pub fn seal(&self, header: &[u8; 26], data: &[u8], frame: &mut Vec<u8>) -> io::Result<()> {
        let pn = self.next.get();
        if pn >= LIMIT {
            return Err(io::Error::other("CCMP packet numbers exhausted"));
        }
        // A failed send must never cause reuse.
        self.next.set(pn + 1);
        let [a, b, c, d, e, f, _, _] = pn.to_le_bytes();
        frame.extend([a, b, 0, 0x20, c, d, e, f]);
        let (nonce, aad) = parameters(header, pn);
        let mut ctx = CipherCtx::new()?;
        ctx.encrypt_init(Some(Cipher::aes_128_ccm()), None, None)?;
        ctx.set_iv_length(nonce.len())?;
        ctx.set_tag_length(8)?;
        ctx.encrypt_init(None, Some(self.key.as_ref()), Some(&nonce))?;
        ctx.set_data_len(data.len())?;
        ctx.cipher_update(&aad, None)?;
        ctx.cipher_update_vec(data, frame)?;
        ctx.cipher_final_vec(frame)?;
        let mut tag = [0; 8];
        ctx.tag(&mut tag)?;
        frame.extend(tag);
        Ok(())
    }

    pub fn open<'a>(
        &self,
        header: &[u8; 26],
        body: &'a mut [u8],
    ) -> Result<(PacketNumber, &'a [u8]), OpenError> {
        let (&mut [a, b, reserved, control, c, d, e, f], sealed) = body
            .split_first_chunk_mut::<8>()
            .ok_or(OpenError::ShortHeader)?;
        if reserved != 0 {
            return Err(OpenError::ReservedByte);
        }
        if control != 0x20 {
            return Err(OpenError::KeyControl);
        }
        let value = u64::from_le_bytes([a, b, c, d, e, f, 0, 0]);
        let (payload, tag) = sealed
            .split_last_chunk_mut::<8>()
            .ok_or(OpenError::ShortTag)?;
        if value == 0 {
            return Err(OpenError::ZeroPacketNumber);
        }
        if payload.is_empty() {
            return Err(OpenError::EmptyPayload);
        }
        let (nonce, aad) = parameters(header, value);
        let mut ctx = CipherCtx::new()?;
        ctx.decrypt_init(Some(Cipher::aes_128_ccm()), None, None)?;
        ctx.set_iv_length(nonce.len())?;
        ctx.set_tag(tag)?;
        ctx.decrypt_init(None, Some(self.key.as_ref()), Some(&nonce))?;
        ctx.set_data_len(payload.len())?;
        ctx.cipher_update(&aad, None)?;
        // CCM verifies the tag during update, unlike GCM.
        let n = ctx
            .cipher_update_inplace(payload, payload.len())
            .map_err(|_| OpenError::VerificationFailed)?;
        if n != payload.len() {
            return Err(OpenError::UnexpectedLength);
        }
        Ok((
            PacketNumber {
                tid: nonce[0],
                value,
            },
            payload,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Independently generated with Python cryptography AESCCM (8-byte tag).
    const INPUT: [u8; 18] = [
        0x20, 0, 3, 14, 16, 0, 0, 0, 0, 0, 0x4f, 3, 0x9c, 2, 0xb4, 0xff, 0x26, 0xff,
    ];
    const HEADER: [u8; 26] = [
        0x88, 0x41, 0, 0, 0x62, 0x45, 0xbd, 1, 2, 3, 0x7e, 2, 3, 4, 5, 6, 0x62, 0x45, 0xbd, 1, 2,
        3, 0x30, 0, 0, 0,
    ];
    const BODY: [u8; 34] = [
        1, 2, 0, 0x20, 3, 4, 5, 6, 0x01, 0x0f, 0xf2, 0x09, 0x6f, 0x83, 0x16, 0x7f, 0xf4, 0x7e,
        0x99, 0x29, 0x8e, 0xa2, 0xb5, 0x8d, 0x2b, 0x9d, 0xf5, 0xff, 0xdf, 0x0a, 0x6d, 0xe3, 0x15,
        0x52,
    ];

    #[test]
    fn independent_vectors_and_tamper_rejection() -> io::Result<()> {
        let key = Key::new(&std::array::from_fn(|i| i as u8), 0x060504030201)?;
        let mut body = BODY;
        let (pn, plain) = key.open(&HEADER, &mut body).unwrap();
        assert_eq!(plain, INPUT);
        assert_eq!(pn.value, 0x060504030201);
        for i in 0..BODY.len() {
            let mut corrupt = BODY;
            corrupt[i] ^= 1;
            assert!(key.open(&HEADER, &mut corrupt).is_err());
        }
        for i in 0..BODY.len() {
            let mut short = BODY;
            assert!(key.open(&HEADER, &mut short[..i]).is_err());
        }
        let mut outbound = HEADER;
        outbound[1] = 0x42;
        outbound[4..10].copy_from_slice(&HEADER[10..16]);
        outbound[10..16].copy_from_slice(&HEADER[4..10]);
        let mut result = Vec::new();
        key.seal(&outbound, &INPUT, &mut result)?;
        assert_eq!(
            crate::hex(&result),
            "01020020030405063acd10632e7cda8859bc73581cc87d7ad505f8da7b10b14ec944"
        );
        Ok(())
    }

    #[test]
    fn rejection_stage_never_returns_an_unauthenticated_payload() {
        let key = Key::new(&std::array::from_fn(|i| i as u8), 1).unwrap();
        for (len, expected) in [
            (7, OpenError::ShortHeader),
            (15, OpenError::ShortTag),
            (16, OpenError::EmptyPayload),
        ] {
            let mut body = BODY;
            assert_eq!(key.open(&HEADER, &mut body[..len]).err(), Some(expected));
        }
        for (index, expected) in [
            (2, OpenError::ReservedByte),
            (3, OpenError::KeyControl),
            (BODY.len() - 1, OpenError::VerificationFailed),
        ] {
            let mut body = BODY;
            body[index] ^= 1;
            assert_eq!(key.open(&HEADER, &mut body).err(), Some(expected));
        }
        let mut body = BODY;
        body[..8].fill(0);
        body[3] = 0x20;
        assert_eq!(
            key.open(&HEADER, &mut body).err(),
            Some(OpenError::ZeroPacketNumber)
        );
    }

    #[test]
    fn pn_never_wraps() {
        assert!(Key::new(&[0; 16], 0).is_err());
        assert!(Key::new(&[0; 16], LIMIT).is_err());
        let last = Key::new(&[1; 16], LIMIT - 1).unwrap();
        last.seal(&HEADER, &INPUT, &mut Vec::new()).unwrap();
        assert!(last.seal(&HEADER, &INPUT, &mut Vec::new()).is_err());
    }
}
