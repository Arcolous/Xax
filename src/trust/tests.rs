// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::*;
use openssl::{
    asn1::{Asn1Integer, Asn1OctetString},
    hash::MessageDigest,
    pkey::Private,
    x509::{
        X509Builder, X509Extension,
        extension::{BasicConstraints, ExtendedKeyUsage, KeyUsage},
    },
};

#[test]
fn pinned_issuer_parameters_are_checked() -> io::Result<()> {
    let pins = issuers()?;
    assert_eq!(pins.rsa.len(), 5);
    for (i, issuer) in pins.rsa.iter().enumerate() {
        assert_eq!(issuer.key.bits(), 2048);
        assert!(
            pins.rsa[..i]
                .iter()
                .all(|other| !other.key.public_eq(&issuer.key))
        );
    }
    pins.ipcs.check_key()?;
    let mut replaced = pins::RSA;
    replaced[0].2 = replaced[1].2;
    assert!(Issuers::checked(&replaced, &pins::IPCS).is_err());
    let mut switched = pins::RSA;
    switched.swap(0, 1);
    assert!(Issuers::checked(&switched, &pins::IPCS).is_err());
    assert!(Issuers::checked(&pins::RSA[1..], &pins::IPCS).is_err());
    let mut changed = pins::IPCS;
    changed[0] ^= 1;
    assert!(Issuers::checked(&pins::RSA, &changed).is_err());
    Ok(())
}

pub fn v2_issuer(xy: &[u8]) -> io::Result<Issuers> {
    Ok(Issuers {
        rsa: vec![],
        ipcs: crate::attestation::point(xy)?,
    })
}

// Sign a controller credential under a fresh key with a real issuer's name.
// Production pins must still reject it. No CA certificate is needed in tests.
struct Fixture {
    issuers: Issuers,
    signer: PKey<Private>,
    device: PKey<Private>,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let signer = PKey::from_rsa(Rsa::generate(2048)?)?;
        let issuer = RsaIssuer {
            name: issuers()?.rsa[0].name.to_owned()?,
            key: PKey::public_key_from_der(&signer.public_key_to_der()?)?,
        };
        Ok(Self {
            issuers: Issuers {
                rsa: vec![issuer],
                ipcs: issuers()?.ipcs.clone(),
            },
            signer,
            device: PKey::from_rsa(Rsa::generate(2048)?)?,
        })
    }

    fn leaf(&self) -> io::Result<X509Builder> {
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        cert.set_serial_number(&*Asn1Integer::from_bn(&*BigNum::from_u32(1)?)?)?;
        cert.set_issuer_name(&self.issuers.rsa[0].name)?;
        // Production leaves use an empty subject and may omit the AKID.
        cert.set_subject_name(&X509NameBuilder::new()?.build())?;
        cert.set_pubkey(&self.device)?;
        cert.set_not_before(&*Asn1Time::days_from_now(0)?)?;
        cert.set_not_after(&*Asn1Time::days_from_now(1)?)?;
        Ok(cert)
    }

    fn unknown_leaf(&self) -> io::Result<X509Builder> {
        let mut cert = self.leaf()?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", "Test controller CA")?;
        cert.set_issuer_name(&name.build())?;
        Ok(cert)
    }

    fn sign(&self, mut cert: X509Builder) -> io::Result<Vec<u8>> {
        cert.append_extension(KeyUsage::new().critical().key_encipherment().build()?)?;
        cert.append_extension(ExtendedKeyUsage::new().other(ACCESSORY_EKU).build()?)?;
        self.sign_as_is(cert)
    }

    fn sign_as_is(&self, mut cert: X509Builder) -> io::Result<Vec<u8>> {
        cert.sign(&self.signer, MessageDigest::sha256())?;
        Ok(cert.build().to_der()?)
    }
}

pub fn v1_device(issuer: Issuer) -> io::Result<(Issuers, Vec<u8>, PKey<Private>)> {
    let fixture = Fixture::new()?;
    let der = match issuer {
        Issuer::Microsoft => fixture.sign(fixture.leaf()?)?,
        Issuer::Unknown => fixture.sign_as_is(fixture.unknown_leaf()?)?,
    };
    Ok((fixture.issuers, der, fixture.device))
}

#[test]
fn v1_binds_the_issuer_name_and_signature_to_the_same_pin() -> io::Result<()> {
    let f = Fixture::new()?;
    let der = f.sign(f.leaf()?)?;
    let (key, issuer) = f.issuers.v1_key(&der)?;
    assert_eq!(issuer, Issuer::Microsoft);
    assert!(key.public_eq(&f.device));
    assert!(issuers()?.v1_key(&der).is_err());

    let mut other_name = f.leaf()?;
    other_name.set_issuer_name(&issuers()?.rsa[1].name)?;
    let other = f.sign(other_name)?;
    assert_eq!(f.issuers.v1_key(&other)?.1, Issuer::Unknown);
    assert!(issuers()?.v1_key(&other).is_err());

    let mut damaged = der.clone();
    *damaged.last_mut().unwrap() ^= 1;
    assert!(f.issuers.v1_key(&damaged).is_err());
    assert!(f.issuers.v1_key(&der[..der.len() - 1]).is_err());
    let mut trailing = der;
    trailing.push(0);
    assert!(f.issuers.v1_key(&trailing).is_err());
    assert!(f.issuers.v1_key(&[0; 1025]).is_err());
    Ok(())
}

#[test]
fn v1_enforces_leaf_dates_key_size_and_extension_constraints() -> io::Result<()> {
    let f = Fixture::new()?;
    let reject = |cert| -> io::Result<()> {
        assert!(f.issuers.v1_key(&f.sign(cert)?).is_err());
        Ok(())
    };
    let mut expired = f.leaf()?;
    expired.set_not_before(&*Asn1Time::from_unix(1)?)?;
    expired.set_not_after(&*Asn1Time::from_unix(2)?)?;
    reject(expired)?;
    let mut future = f.leaf()?;
    future.set_not_before(&*Asn1Time::days_from_now(1)?)?;
    future.set_not_after(&*Asn1Time::days_from_now(2)?)?;
    reject(future)?;
    let mut small = f.leaf()?;
    small.set_pubkey(&*PKey::from_rsa(Rsa::generate(1024)?)?)?;
    reject(small)?;

    let mut ca = f.leaf()?;
    ca.append_extension(BasicConstraints::new().critical().ca().build()?)?;
    reject(ca)?;
    let mut unknown = f.leaf()?;
    unknown.append_extension(X509Extension::new_from_der(
        &*Asn1Object::from_str("1.2.3.4.5.6")?,
        true,
        &*Asn1OctetString::new_from_bytes(&[5, 0])?,
    )?)?;
    reject(unknown)?;
    let mut duplicate = f.leaf()?;
    duplicate.append_extension(KeyUsage::new().key_encipherment().build()?)?;
    reject(duplicate)?;
    Ok(())
}

#[test]
fn v1_pinned_issuer_requires_encipherment_and_accessory_purpose() -> io::Result<()> {
    let f = Fixture::new()?;
    for usage in [
        None,
        Some(KeyUsage::new().digital_signature().build()?),
        Some(KeyUsage::new().key_encipherment().key_cert_sign().build()?),
    ] {
        let mut cert = f.leaf()?;
        if let Some(usage) = usage {
            cert.append_extension(usage)?;
        }
        cert.append_extension(ExtendedKeyUsage::new().other(ACCESSORY_EKU).build()?)?;
        assert!(f.issuers.v1_key(&f.sign_as_is(cert)?).is_err());
    }
    for purpose in [
        None,
        Some(ExtendedKeyUsage::new().client_auth().build()?),
        Some(ExtendedKeyUsage::new().other("1.2.3.4.5.6").build()?),
        Some(ExtendedKeyUsage::new().other("2.5.29.37.0").build()?),
    ] {
        let mut cert = f.leaf()?;
        cert.append_extension(KeyUsage::new().key_encipherment().build()?)?;
        if let Some(purpose) = purpose {
            cert.append_extension(purpose)?;
        }
        assert!(f.issuers.v1_key(&f.sign_as_is(cert)?).is_err());
    }
    Ok(())
}

#[test]
fn v1_unknown_issuer_allows_missing_usage_vendor_purpose_and_expiration() -> io::Result<()> {
    let f = Fixture::new()?;
    let accept = |cert| -> io::Result<()> {
        let (key, issuer) = issuers()?.v1_key(&f.sign_as_is(cert)?)?;
        assert_eq!(issuer, Issuer::Unknown);
        assert!(key.public_eq(&f.device));
        Ok(())
    };
    accept(f.unknown_leaf()?)?;
    let mut no_purpose = f.unknown_leaf()?;
    no_purpose.append_extension(KeyUsage::new().key_encipherment().build()?)?;
    accept(no_purpose)?;
    let mut vendor = f.unknown_leaf()?;
    vendor.append_extension(ExtendedKeyUsage::new().other("1.2.3.4.5.6").build()?)?;
    accept(vendor)?;
    let mut mixed = f.unknown_leaf()?;
    mixed.append_extension(
        ExtendedKeyUsage::new()
            .client_auth()
            .other("1.2.3.4.5.6")
            .build()?,
    )?;
    accept(mixed)?;
    let mut unrestricted = f.unknown_leaf()?;
    unrestricted.append_extension(ExtendedKeyUsage::new().other("2.5.29.37.0").build()?)?;
    accept(unrestricted)?;
    let mut expired = f.unknown_leaf()?;
    expired.set_not_before(&*Asn1Time::from_unix(1)?)?;
    expired.set_not_after(&*Asn1Time::from_unix(2)?)?;
    accept(expired)?;
    Ok(())
}

#[test]
fn v1_unknown_issuer_still_requires_a_valid_device_key_and_compatible_usage() -> io::Result<()> {
    let f = Fixture::new()?;
    let reject = |cert| -> io::Result<()> {
        assert!(issuers()?.v1_key(&f.sign_as_is(cert)?).is_err());
        Ok(())
    };
    for extension in [
        KeyUsage::new().digital_signature().build()?,
        KeyUsage::new().key_encipherment().key_cert_sign().build()?,
        ExtendedKeyUsage::new().client_auth().build()?,
        ExtendedKeyUsage::new().build()?,
        X509Extension::new_from_der(
            &*Asn1Object::from_str("2.5.29.37")?,
            false,
            &*Asn1OctetString::new_from_bytes(&[5, 0])?,
        )?,
        BasicConstraints::new().critical().ca().build()?,
    ] {
        let mut cert = f.unknown_leaf()?;
        cert.append_extension(extension)?;
        reject(cert)?;
    }
    let mut duplicate = f.unknown_leaf()?;
    for _ in 0..2 {
        duplicate.append_extension(ExtendedKeyUsage::new().other(ACCESSORY_EKU).build()?)?;
    }
    reject(duplicate)?;
    let mut future = f.unknown_leaf()?;
    future.set_not_before(&*Asn1Time::days_from_now(1)?)?;
    future.set_not_after(&*Asn1Time::days_from_now(2)?)?;
    reject(future)?;
    let mut reversed = f.unknown_leaf()?;
    reversed.set_not_before(&*Asn1Time::from_unix(2)?)?;
    reversed.set_not_after(&*Asn1Time::from_unix(1)?)?;
    reject(reversed)?;
    let mut small = f.unknown_leaf()?;
    small.set_pubkey(&*PKey::from_rsa(Rsa::generate(1024)?)?)?;
    reject(small)?;
    Ok(())
}

#[test]
fn v1_checks_an_optional_authority_key_identifier() -> io::Result<()> {
    let f = Fixture::new()?;
    let check = |akid: &[u8]| -> io::Result<bool> {
        let mut cert = f.leaf()?;
        cert.append_extension(X509Extension::new_from_der(
            &*Asn1Object::from_str("2.5.29.35")?,
            false,
            &*Asn1OctetString::new_from_bytes(akid)?,
        )?)?;
        Ok(f.issuers.v1_key(&f.sign(cert)?).is_ok())
    };
    let id = sha1(&f.signer.rsa()?.public_key_to_der_pkcs1()?);
    let mut akid = [&[0x30, 22, 0x80, 20][..], &id].concat();
    assert!(check(&akid)?);
    akid[4] ^= 1;
    assert!(!check(&akid)?);
    // A separate issuer/serial reference cannot be validated with a key alone.
    assert!(!check(&[0x30, 9, 0xa1, 4, 0xa4, 2, 0x30, 0, 0x82, 1, 1])?);
    Ok(())
}

#[test]
#[ignore = "set XAX_TEST_GIP_CERT to the DER leaf from a captured GIP certificate message"]
fn production_accessory_credential() -> io::Result<()> {
    let path = std::env::var_os("XAX_TEST_GIP_CERT")
        .ok_or_else(|| Error::other("missing XAX_TEST_GIP_CERT"))?;
    let (key, issuer) = issuers()?.v1_key(&std::fs::read(path)?)?;
    assert_eq!(issuer, Issuer::Microsoft);
    assert_eq!(key.rsa()?.size(), 256);
    Ok(())
}
