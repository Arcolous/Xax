//! A dedicated trust store for accessory credentials. The controller only supplies its leaf.
use foreign_types::{ForeignType, ForeignTypeRef};
use openssl::{
    asn1::Asn1Object,
    nid::Nid,
    stack::Stack,
    x509::{
        X509, X509KeyUsage, X509Ref, X509StoreContext, store::X509StoreBuilder,
        verify::X509VerifyFlags,
    },
};
use std::io::{self, Error};

// The installer caches public inputs outside the distributed executable.
// Pin the complete byte stream before exposing any certificate to OpenSSL.
const FETCH_TRUST: &str = include_str!("../packaging/fetch-trust.sh");

fn pinned_digest() -> Option<&'static str> {
    FETCH_TRUST
        .lines()
        .find_map(|line| line.strip_prefix("readonly digest="))
}

pub fn fingerprint(bytes: &[u8]) -> String {
    crate::hex(&openssl::sha::sha256(bytes))
}

pub struct Bundle {
    bytes: Vec<u8>,
}

impl Bundle {
    fn checked(bytes: Vec<u8>) -> io::Result<Self> {
        if bytes.len() != 16084 || Some(fingerprint(&bytes).as_str()) != pinned_digest() {
            return Err(Error::new(
                io::ErrorKind::InvalidData,
                "accessory trust checksum mismatch",
            ));
        }
        Ok(Self { bytes })
    }

    pub fn components(&self) -> (&[u8], &[u8], &[u8]) {
        // The pinned bundle is two CA certificates, five class issuers and one IPCS key.
        let (chain, rest) = self.bytes.split_at(4931);
        let (issuers, key) = rest.split_at(10975);
        (chain, issuers, key)
    }
}

pub fn load() -> io::Result<&'static Bundle> {
    static BUNDLE: std::sync::OnceLock<Bundle> = std::sync::OnceLock::new();
    if let Some(bundle) = BUNDLE.get() {
        return Ok(bundle);
    }
    let local = std::path::Path::new("/var/lib/xax/xax-trust.pem");
    let installed = if local.is_file() {
        local
    } else {
        std::path::Path::new("/usr/local/share/xax/xax-trust.pem")
    };
    let bytes = match std::fs::read(installed) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            #[cfg(test)]
            let bytes = std::fs::read(".xax-local/xax-trust.pem")?;
            #[cfg(not(test))]
            let bytes = {
                let output = std::process::Command::new("bash")
                    .args(["-c", FETCH_TRUST, "xax-trust"])
                    .output()?;
                if !output.status.success() {
                    return Err(Error::other(format!(
                        "could not obtain accessory trust data: {}",
                        String::from_utf8_lossy(&output.stderr)
                    )));
                }
                output.stdout
            };
            bytes
        }
        Err(e) => return Err(e),
    };
    let verified = Bundle::checked(bytes)?;
    Ok(BUNDLE.get_or_init(|| verified))
}

fn ca(cert: &X509Ref) -> bool {
    // OpenSSL caches the parsed Basic Constraints and Key Usage extensions.
    let flags = unsafe { openssl_sys::X509_get_extension_flags(cert.as_ptr()) };
    flags & openssl_sys::EXFLAG_CA != 0 && flags & openssl_sys::EXFLAG_INVALID == 0
}
const ACCESSORY_EKU: &str = "1.3.6.1.4.1.311.120.3.1";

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
pub fn verify(der: &[u8], authority: &[u8], permitted_issuers: &[u8]) -> io::Result<X509> {
    let leaf = X509::from_der(der)?;
    if leaf.to_der()? != der
        || ca(&leaf)
        || !has_accessory_purpose(&leaf)?
        || leaf.key_usage().is_none_or(|u| {
            !u.contains(X509KeyUsage::KEY_ENCIPHERMENT) || u.contains(X509KeyUsage::KEY_CERT_SIGN)
        })
    {
        return Err(Error::other("invalid RSA accessory end-entity certificate"));
    }
    let mut store = X509StoreBuilder::new()?;
    // Production leaves have an empty subject and omit AKID. OpenSSL's
    // normal chain validation checks signatures, time, CA constraints and
    // path lengths. The EKU and authorized issuing CA bind the accessory role.
    store.set_flags(X509VerifyFlags::CHECK_SS_SIGNATURE)?;
    let mut issuers = Stack::new()?;
    let mut roots = 0;
    let allowed = X509::stack_from_pem(permitted_issuers)?;
    if allowed.is_empty() {
        return Err(Error::other("no authorized accessory issuers"));
    }
    for cert in X509::stack_from_pem(authority)?
        .into_iter()
        .chain(allowed.iter().cloned())
    {
        if !ca(&cert) {
            return Err(Error::other(
                "accessory CA bundle contains a non-CA certificate",
            ));
        }
        if cert.subject_name().try_cmp(cert.issuer_name())?.is_eq() {
            store.add_cert(cert)?;
            roots += 1;
        } else {
            issuers.push(cert)?
        }
    }
    if roots == 0 {
        return Err(Error::other("accessory CA bundle has no trust anchor"));
    }
    let store = store.build();
    let mut ctx = X509StoreContext::new()?;
    let (valid, issuer_allowed, result) = ctx.init(&store, &leaf, &issuers, |ctx| {
        let valid = ctx.verify_cert()?;
        let issuer_allowed = ctx
            .chain()
            .and_then(|chain| chain.get(1))
            .is_some_and(|issuer| allowed.iter().any(|cert| issuer == cert.as_ref()));
        Ok((valid, issuer_allowed, ctx.error()))
    })?;
    if !valid {
        return Err(Error::other(format!(
            "accessory certificate chain rejected: {result}"
        )));
    }
    if !issuer_allowed {
        return Err(Error::other(
            "certificate not issued by an authorized Xbox accessory CA",
        ));
    }
    Ok(leaf)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use openssl::{
        asn1::{Asn1Integer, Asn1Time},
        bn::BigNum,
        hash::MessageDigest,
        pkey::{PKey, Private},
        rsa::Rsa,
        x509::{
            X509NameBuilder,
            extension::{AuthorityKeyIdentifier, BasicConstraints, KeyUsage, SubjectKeyIdentifier},
        },
    };
    #[test]
    fn trust_pin_is_present_and_well_formed() {
        let pin = super::pinned_digest().expect("missing accessory trust pin");
        assert_eq!(pin.len(), 64);
        assert!(
            pin.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    #[test]
    fn corrupted_trust_material_is_rejected() {
        assert!(super::Bundle::checked(vec![0; 16084]).is_err());
        assert!(super::Bundle::checked(Vec::new()).is_err());
    }

    #[test]
    #[ignore = "requires the installed or local Microsoft trust bundle"]
    fn pinned_bundle_contains_expected_issuers() -> io::Result<()> {
        let (roots, issuers, key) = load()?.components();
        let chain = X509::stack_from_pem(roots)?;
        let classes = X509::stack_from_pem(issuers)?;
        assert_eq!((chain.len(), classes.len()), (2, 5));
        let root = chain[1].public_key()?;
        let intermediate = chain[0].public_key()?;
        assert!(chain[1].verify(&root)? && chain[0].verify(&root)?);
        for issuer in classes {
            assert!(ca(&issuer) && issuer.verify(&intermediate)?);
        }
        PKey::public_key_from_pem(key)?.ec_key()?.check_key()?;
        Ok(())
    }

    pub struct Credential {
        pub cert: X509,
        pub key: PKey<Private>,
    }
    pub fn issue(
        serial: u32,
        issuer: Option<&Credential>,
        authority: bool,
        encrypt: bool,
        valid: (i64, i64),
    ) -> io::Result<Credential> {
        let key = PKey::from_rsa(Rsa::generate(2048)?)?;
        let mut name = X509NameBuilder::new()?;
        name.append_entry_by_text("CN", &format!("Xax test {serial}"))?;
        let name = name.build();
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        let serial = Asn1Integer::from_bn(&*BigNum::from_u32(serial)?)?;
        cert.set_serial_number(&serial)?;
        cert.set_subject_name(&name)?;
        cert.set_issuer_name(issuer.map_or(&name, |i| i.cert.subject_name()))?;
        cert.set_pubkey(&key)?;
        cert.set_not_before(&*Asn1Time::from_unix(valid.0)?)?;
        cert.set_not_after(&*Asn1Time::from_unix(valid.1)?)?;
        let mut bc = BasicConstraints::new();
        let mut ku = KeyUsage::new();
        if authority {
            bc.ca();
            ku.key_cert_sign().crl_sign();
        } else if encrypt {
            ku.key_encipherment();
        } else {
            ku.digital_signature();
        }
        cert.append_extension(bc.critical().build()?)?;
        cert.append_extension(ku.critical().build()?)?;
        if !authority {
            cert.append_extension(
                openssl::x509::extension::ExtendedKeyUsage::new()
                    .other(ACCESSORY_EKU)
                    .build()?,
            )?;
        }
        let ski = SubjectKeyIdentifier::new()
            .build(&cert.x509v3_context(issuer.map(|i| &*i.cert), None))?;
        cert.append_extension(ski)?;
        if let Some(i) = issuer {
            let aki = AuthorityKeyIdentifier::new()
                .keyid(true)
                .build(&cert.x509v3_context(Some(&i.cert), None))?;
            cert.append_extension(aki)?;
        }
        cert.sign(issuer.map_or(&key, |i| &i.key), MessageDigest::sha256())?;
        Ok(Credential {
            cert: cert.build(),
            key,
        })
    }
    pub fn dates() -> (i64, i64) {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        (t - 3600, t + 3600)
    }
    #[test]
    fn chain_requires_authorized_issuer_dates_key_use_and_signature() -> io::Result<()> {
        let dates = dates();
        let root = issue(1, None, true, false, dates)?;
        let issuer = issue(2, Some(&root), true, false, dates)?;
        let leaf = issue(3, Some(&issuer), false, true, dates)?;
        let bundle = root.cert.to_pem()?;
        let permitted = issuer.cert.to_pem()?;
        let der = leaf.cert.to_der()?;
        assert!(verify(&der, &bundle, &permitted).is_ok());
        // A valid signing path to the root still requires a permitted immediate issuer.
        assert!(
            verify(
                &der,
                &[bundle.clone(), permitted.clone()].concat(),
                &root.cert.to_pem()?
            )
            .is_err()
        );
        assert!(verify(&der, &root.cert.to_pem()?, &root.cert.to_pem()?).is_err());
        assert!(verify(&der, &issuer.cert.to_pem()?, &permitted).is_err());
        assert!(
            verify(
                &issue(4, Some(&issuer), false, false, dates)?
                    .cert
                    .to_der()?,
                &bundle,
                &permitted
            )
            .is_err()
        );
        assert!(
            verify(
                &issue(5, Some(&issuer), false, true, (1, 2))?
                    .cert
                    .to_der()?,
                &bundle,
                &permitted
            )
            .is_err()
        );
        assert!(
            verify(
                &issue(6, Some(&issuer), false, true, (dates.1, dates.1 + 3600))?
                    .cert
                    .to_der()?,
                &bundle,
                &permitted
            )
            .is_err()
        );
        assert!(verify(&der, &leaf.cert.to_pem()?, &permitted).is_err());
        assert!(verify(&issuer.cert.to_der()?, &bundle, &permitted).is_err());
        let mut corrupt = der;
        *corrupt.last_mut().unwrap() ^= 1;
        assert!(verify(&corrupt, &bundle, &permitted).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "set XAX_TEST_GIP_CERT to the DER leaf from a captured GIP certificate message"]
    fn production_accessory_credential() -> io::Result<()> {
        let path = std::env::var_os("XAX_TEST_GIP_CERT")
            .ok_or_else(|| Error::other("missing XAX_TEST_GIP_CERT"))?;
        let (roots, issuers, _) = load()?.components();
        let leaf = verify(&std::fs::read(path)?, roots, issuers)?;
        assert_eq!(leaf.public_key()?.rsa()?.size(), 256);
        Ok(())
    }
}
