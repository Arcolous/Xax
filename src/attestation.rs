// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Host verification of GIP v2 measured boot, IPCS credentials and ephemeral keys.
use openssl::{
    bn::{BigNum, BigNumContext},
    derive::Deriver,
    ec::{EcGroup, EcKey, EcPoint, PointConversionForm},
    ecdsa::EcdsaSig,
    nid::Nid,
    pkey::{PKey, Public},
    sha::{Sha256, sha256},
};
use std::io::{self, Error};
use zeroize::Zeroizing;

fn hash_pair(first: &[u8], second: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(first);
    hash.update(second);
    hash.finish()
}
pub(crate) fn point(xy: &[u8]) -> io::Result<EcKey<Public>> {
    let raw: &[u8; 64] = xy
        .try_into()
        .map_err(|_| Error::other("invalid GIP v2 public key length"))?;
    let mut sec1 = [4; 65];
    sec1[1..].copy_from_slice(raw);
    let curve = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let mut ctx = BigNumContext::new()?;
    let point = EcPoint::from_bytes(&curve, &sec1, &mut ctx)?;
    let key = EcKey::from_public_key(&curve, &point)?;
    key.check_key()?;
    Ok(key)
}
fn verify(key: &EcKey<Public>, digest: &[u8; 32], signature: &[u8]) -> io::Result<()> {
    let bytes: &[u8; 64] = signature
        .try_into()
        .map_err(|_| Error::other("invalid GIP v2 signature length"))?;
    let sig = EcdsaSig::from_private_components(
        BigNum::from_slice(&bytes[..32])?,
        BigNum::from_slice(&bytes[32..])?,
    )?;
    if !sig.verify(digest, key)? {
        return Err(Error::other("GIP v2 ECDSA signature did not verify"));
    }
    Ok(())
}

pub struct Measurement {
    reported: [u8; 32],
    matches_components: bool,
}

impl Measurement {
    pub fn hello(body: &[u8]) -> io::Result<Self> {
        let body: &[u8; 172] = body
            .try_into()
            .map_err(|_| Error::other("invalid GIP v2 device hello length"))?;
        let flags = u32::from_be_bytes(body[36..40].try_into().unwrap());
        let count = usize::from(body[40]);
        let components = body[76..]
            .as_chunks::<32>()
            .0
            .get(..count)
            .ok_or_else(|| Error::other("invalid GIP v2 boot measurement count"))?;
        let iv = [if flags & 0x20 != 0 { 0xff } else { 0 }; 32];
        let mut config = [0; 32];
        config[..4].copy_from_slice(&flags.to_le_bytes());
        let mut measurement = hash_pair(&iv, &config);
        for component in components {
            measurement = hash_pair(&measurement, component);
        }
        // Hello precedes the credential. Preserve the exact digest the
        // device must sign and decide whether to require a match later.
        let reported = body[44..76].try_into().unwrap();
        Ok(Self {
            reported,
            matches_components: !components.is_empty() && measurement == reported,
        })
    }

    pub fn credential(&self, body: &[u8], issuer: &EcKey<Public>) -> io::Result<Credential> {
        let body: &[u8; 768] = body
            .try_into()
            .map_err(|_| Error::other("invalid IPCS credential length"))?;
        if &body[..4] != b"IPCS" {
            return Err(Error::other("invalid IPCS credential"));
        }
        // The issuer signs the 192-byte record. The remaining bytes after the
        // P1363 signature have no role in selecting an issuer or device key.
        // Issuer 1 must pass both pinned checks. Other IDs, including zero,
        // still require the device signature and Finished proof.
        let issuer = if body[7] == 1 {
            if !self.matches_components {
                return Err(Error::other("GIP v2 measured boot digest mismatch"));
            }
            verify(issuer, &sha256(&body[..192]), &body[192..256])?;
            crate::trust::Issuer::Microsoft
        } else {
            crate::trust::Issuer::Unknown
        };
        Ok(Credential {
            issuer,
            device_key: point(&body[12..76])?,
            fingerprint: sha256(&body[12..76]),
            measurement: self.reported,
        })
    }
}

pub struct Credential {
    pub issuer: crate::trust::Issuer,
    device_key: EcKey<Public>,
    fingerprint: [u8; 32],
    measurement: [u8; 32],
}
impl Credential {
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }

    pub fn authenticate_key(&self, host_nonce: &[u8; 32], body: &[u8]) -> io::Result<PKey<Public>> {
        let body: &[u8; 128] = body
            .try_into()
            .map_err(|_| Error::other("invalid GIP v2 signed key length"))?;
        let challenge = hash_pair(&body[..64], host_nonce);
        verify(
            &self.device_key,
            &hash_pair(&self.measurement, &challenge),
            &body[64..],
        )?;
        Ok(PKey::from_ec_key(point(&body[..64])?)?)
    }
}
pub fn agreement(peer: &PKey<Public>) -> io::Result<(Vec<u8>, Zeroizing<[u8; 32]>)> {
    let curve = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let key = EcKey::generate(&curve)?;
    let mut ctx = BigNumContext::new()?;
    let public = key
        .public_key()
        .to_bytes(&curve, PointConversionForm::UNCOMPRESSED, &mut ctx)?;
    let key = PKey::from_ec_key(key)?;
    let mut derive = Deriver::new(&key)?;
    derive.set_peer(peer)?;
    let shared = Zeroizing::new(derive.derive_to_vec()?);
    Ok((public[1..].to_vec(), Zeroizing::new(sha256(&shared))))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use openssl::pkey::Private;

    pub(crate) fn hello(flags: u32, count: u8) -> [u8; 172] {
        let mut body = [0; 172];
        body[36..40].copy_from_slice(&flags.to_be_bytes());
        body[40] = count;
        let mut first = [0; 64];
        if flags & 0x20 != 0 {
            first[..32].fill(0xff);
        }
        first[32..36].copy_from_slice(&flags.to_le_bytes());
        let mut digest = sha256(&first);
        for (index, part) in body[76..]
            .as_chunks_mut::<32>()
            .0
            .iter_mut()
            .take(usize::from(count))
            .enumerate()
        {
            part.fill(index as u8 + 1);
            digest = sha256(&[&digest[..], part].concat());
        }
        body[44..76].copy_from_slice(&digest);
        body
    }

    pub(crate) fn public(key: &EcKey<Private>) -> io::Result<Vec<u8>> {
        let mut ctx = BigNumContext::new()?;
        Ok(key
            .public_key()
            .to_bytes(key.group(), PointConversionForm::UNCOMPRESSED, &mut ctx)?[1..]
            .to_vec())
    }

    pub(crate) fn signature(key: &EcKey<Private>, digest: &[u8; 32]) -> io::Result<Vec<u8>> {
        let signature = EcdsaSig::sign(digest, key)?;
        let mut bytes = signature.r().to_vec_padded(32)?;
        bytes.extend(signature.s().to_vec_padded(32)?);
        Ok(bytes)
    }

    fn signed_credential(device: &EcKey<Private>) -> io::Result<([u8; 768], EcKey<Public>)> {
        let issuer = EcKey::generate(device.group())?;
        let mut cert = [0; 768];
        cert[..8].copy_from_slice(b"IPCS\x01\x01\x01\x01");
        cert[12..76].copy_from_slice(&public(device)?);
        let sig = signature(&issuer, &sha256(&cert[..192]))?;
        cert[192..256].copy_from_slice(&sig);
        Ok((cert, point(&public(&issuer)?)?))
    }

    #[test]
    fn pinned_issuer_checks_boot_count_flags_and_component_order() -> io::Result<()> {
        let curve = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let (cert, issuer) = signed_credential(&EcKey::generate(&curve)?)?;
        for flags in [0x44, 0x0102_0320] {
            for count in 1..=3 {
                let mut body = hello(flags, count);
                Measurement::hello(&body)?.credential(&cert, &issuer)?;
                body[76 + 32 * (count as usize - 1)] ^= 1;
                assert!(
                    Measurement::hello(&body)?
                        .credential(&cert, &issuer)
                        .is_err()
                );
            }
        }
        let mut body = hello(0x44, 0);
        assert!(
            Measurement::hello(&body)?
                .credential(&cert, &issuer)
                .is_err()
        );
        assert!(Measurement::hello(&body[1..]).is_err());
        for count in [4, 255] {
            body[40] = count;
            assert!(Measurement::hello(&body).is_err());
        }
        Ok(())
    }

    #[test]
    fn unknown_issuer_still_binds_the_reported_boot_digest_to_the_device_key() -> io::Result<()> {
        let curve = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let device = EcKey::generate(&curve)?;
        let (mut cert, issuer) = signed_credential(&device)?;
        let nonce = [0x55; 32];
        let mut signed_key = public(&EcKey::generate(&curve)?)?;
        let challenge = sha256(&[&signed_key[..], &nonce].concat());
        let mut boot = hello(0x44, 2);
        boot[44..76].fill(0xab);
        let digest = sha256(&[&boot[44..76], &challenge].concat());
        signed_key.extend(signature(&device, &digest)?);
        let measurement = Measurement::hello(&boot)?;
        boot[44] ^= 1;
        let altered = Measurement::hello(&boot)?;
        for id in [0, 2] {
            cert[7] = id;
            let credential = measurement.credential(&cert, &issuer)?;
            assert_eq!(credential.issuer, crate::trust::Issuer::Unknown);
            credential.authenticate_key(&nonce, &signed_key)?;
            assert!(
                altered
                    .credential(&cert, &issuer)?
                    .authenticate_key(&nonce, &signed_key)
                    .is_err()
            );
            assert!(credential.authenticate_key(&[0; 32], &signed_key).is_err());
        }
        cert[12..76].fill(0);
        assert!(measurement.credential(&cert, &issuer).is_err());
        Ok(())
    }

    #[test]
    fn issuer_and_device_signatures_bind_the_measurement_nonce_and_key() -> io::Result<()> {
        let curve = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
        let device = EcKey::generate(&curve)?;
        let ephemeral = EcKey::generate(&curve)?;
        let (cert, issuer) = signed_credential(&device)?;
        let boot = hello(0x44, 2);
        let measurement = Measurement::hello(&boot)?;
        let wrong_issuer = &crate::trust::issuers()?.ipcs;
        assert!(measurement.credential(&cert, wrong_issuer).is_err());
        assert!(measurement.credential(&cert[..767], &issuer).is_err());
        for index in [0, 6, 12, 191, 192, 255] {
            let mut altered = cert;
            altered[index] ^= 1;
            assert!(measurement.credential(&altered, &issuer).is_err());
        }
        let credential = measurement.credential(&cert, &issuer)?;
        let nonce = [0x55; 32];
        let mut signed_key = public(&ephemeral)?;
        let challenge = sha256(&[&signed_key[..], &nonce].concat());
        let digest = sha256(&[&boot[44..76], &challenge].concat());
        signed_key.extend(signature(&device, &digest)?);
        let peer = credential.authenticate_key(&nonce, &signed_key)?;
        assert!(
            credential
                .authenticate_key(&[0x56; 32], &signed_key)
                .is_err()
        );
        assert!(
            credential
                .authenticate_key(&nonce, &signed_key[..127])
                .is_err()
        );
        let other_boot = Measurement::hello(&hello(0x20, 2))?.credential(&cert, &issuer)?;
        assert!(other_boot.authenticate_key(&nonce, &signed_key).is_err());
        signed_key[127] ^= 1;
        assert!(credential.authenticate_key(&nonce, &signed_key).is_err());
        signed_key[127] ^= 1;
        signed_key[..64].copy_from_slice(&public(&device)?);
        assert!(credential.authenticate_key(&nonce, &signed_key).is_err());
        assert!(point(&[0; 64]).is_err());

        let (host_public, premaster) = agreement(&peer)?;
        let host = PKey::from_ec_key(point(&host_public)?)?;
        let ephemeral = PKey::from_ec_key(ephemeral)?;
        let mut device_agreement = Deriver::new(&ephemeral)?;
        device_agreement.set_peer(&host)?;
        let shared = Zeroizing::new(device_agreement.derive_to_vec()?);
        assert_eq!(*premaster, sha256(&shared));
        assert_ne!(host_public, agreement(&peer)?.0);
        Ok(())
    }
}
