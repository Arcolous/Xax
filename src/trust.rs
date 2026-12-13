//! Direct issuer pins for GIP. Controllers supply their own credentials.
mod pins;

use foreign_types::{ForeignType, ForeignTypeRef};
use openssl::{
    asn1::{Asn1Object, Asn1Time},
    bn::BigNum,
    ec::EcKey,
    nid::Nid,
    pkey::{Id, PKey, Public},
    rsa::Rsa,
    sha::{Sha256, sha1},
    stack::Stack,
    x509::{X509, X509KeyUsage, X509Name, X509NameBuilder, X509Ref},
};
use std::{
    io::{self, Error},
    sync::OnceLock,
};

const PIN_DIGEST: &str = "613784cfca822f6f7663433e58c436c49f9c6db8cdd338548e6c8291ebac5465";
const ACCESSORY_EKU: &str = "1.3.6.1.4.1.311.120.3.1";
pub const V1_CERTIFICATE_LIMIT: u16 = 1024;

pub fn fingerprint(bytes: &[u8]) -> String {
    crate::hex(&openssl::sha::sha256(bytes))
}

struct RsaIssuer {
    name: X509Name,
    key: PKey<Public>,
}

pub struct Issuers {
    rsa: Vec<RsaIssuer>,
    pub ipcs: EcKey<Public>,
}

pub fn issuers() -> io::Result<&'static Issuers> {
    static VERIFIED: OnceLock<Issuers> = OnceLock::new();
    if let Some(issuers) = VERIFIED.get() {
        return Ok(issuers);
    }
    let checked = Issuers::checked(&pins::RSA, &pins::IPCS)?;
    Ok(VERIFIED.get_or_init(|| checked))
}

impl Issuers {
    fn checked(rsa_pins: &[(u8, u8, &str)], ipcs: &[u8; 64]) -> io::Result<Self> {
        let mut digest = Sha256::new();
        let mut rsa = Vec::with_capacity(rsa_pins.len());
        for (index, &(class, subclass, modulus)) in rsa_pins.iter().enumerate() {
            let key = PKey::from_rsa(Rsa::from_public_components(
                BigNum::from_hex_str(modulus)?,
                BigNum::from_u32(pins::RSA_EXPONENT)?,
            )?)?;
            digest.update(&[class, subclass]);
            digest.update(&key.public_key_to_der()?);

            // Match the signed issuer name using OpenSSL's canonical comparison.
            // The same name may use different ASN.1 string encodings on the wire.
            let mut name = X509NameBuilder::new()?;
            name.append_entry_by_text("C", "DE")?;
            name.append_entry_by_text("ST", "Saxony")?;
            name.append_entry_by_text("O", &format!("Subclass {subclass:04}"))?;
            name.append_entry_by_text("OU", &format!("Class {class:02}"))?;
            name.append_entry_by_text(
                "CN",
                &format!("Xbox Accessories Class Prod CA {:03}", index + 1),
            )?;
            rsa.push(RsaIssuer {
                name: name.build(),
                key,
            });
        }
        digest.update(ipcs);
        if crate::hex(&digest.finish()) != PIN_DIGEST {
            return Err(Error::new(
                io::ErrorKind::InvalidData,
                "accessory issuer checksum mismatch",
            ));
        }
        Ok(Self {
            rsa,
            ipcs: crate::attestation::point(ipcs)?,
        })
    }

    pub fn verify_v1(&self, der: &[u8]) -> io::Result<PKey<Public>> {
        if der.len() > usize::from(V1_CERTIFICATE_LIMIT) {
            return Err(Error::other("oversized accessory certificate"));
        }
        let leaf = X509::from_der(der)?;
        // X509_verify checks only the signature. Enforce the end-entity
        // constraints and validity interval before accepting the device key.
        let now = Asn1Time::days_from_now(0)?;
        let flags = unsafe { openssl_sys::X509_get_extension_flags(leaf.as_ptr()) };
        const REJECT: u32 = openssl_sys::EXFLAG_CA
            | openssl_sys::EXFLAG_INVALID
            | openssl_sys::EXFLAG_INVALID_POLICY
            | openssl_sys::EXFLAG_CRITICAL
            | openssl_sys::EXFLAG_PROXY;
        if leaf.to_der()? != der
            || flags & REJECT != 0
            || leaf.not_before().compare(&now)?.is_gt()
            || !leaf.not_after().compare(&now)?.is_gt()
            || !has_accessory_purpose(&leaf)?
            || leaf.key_usage().is_none_or(|u| {
                !u.contains(X509KeyUsage::KEY_ENCIPHERMENT)
                    || u.contains(X509KeyUsage::KEY_CERT_SIGN)
            })
        {
            return Err(Error::other("invalid RSA accessory end-entity certificate"));
        }
        for issuer in &self.rsa {
            if !leaf.issuer_name().try_cmp(&issuer.name)?.is_eq() {
                continue;
            }
            // A key pin can check the optional key ID (RFC 5280 §4.2.1.2).
            // Never ignore a reference to a specific issuer certificate.
            if leaf.authority_issuer().is_some() || leaf.authority_serial().is_some() {
                return Err(Error::other("unsupported accessory authority reference"));
            }
            if let Some(id) = leaf.authority_key_id()
                && id.as_slice() != sha1(&issuer.key.rsa()?.public_key_to_der_pkcs1()?)
            {
                return Err(Error::other("accessory authority identifier mismatch"));
            }
            if !leaf.verify(&issuer.key)? {
                return Err(Error::other("invalid accessory certificate signature"));
            }
            let key = leaf.public_key()?;
            if key.id() != Id::RSA || key.bits() != 2048 {
                return Err(Error::other("expected RSA-2048 accessory certificate"));
            }
            return Ok(key);
        }
        Err(Error::other("unknown Xbox accessory issuer"))
    }
}

fn has_accessory_purpose(cert: &X509Ref) -> io::Result<bool> {
    // X509_get_ext_d2i allocates a STACK_OF(ASN1_OBJECT) for extendedKeyUsage.
    // The owning Stack frees both it and its elements.
    let ptr = unsafe {
        openssl_sys::X509_get_ext_d2i(
            cert.as_ptr(),
            Nid::EXT_KEY_USAGE.as_raw(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ptr.is_null() {
        return Ok(false);
    }
    let purposes = unsafe { Stack::<Asn1Object>::from_ptr(ptr.cast()) };
    let expected = Asn1Object::from_str(ACCESSORY_EKU)?;
    Ok(purposes
        .iter()
        .any(|oid| unsafe { openssl_sys::OBJ_cmp(oid.as_ptr(), expected.as_ptr()) } == 0))
}

#[cfg(test)]
pub mod tests;
