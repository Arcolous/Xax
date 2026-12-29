// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Accessory authentication messages follow Microsoft DevAuthE's HostGetRequest
//! and HostSetResponse and the Windows USB exchanges documented in TEST.md.
use crate::attestation::{self, Credential, Measurement};
use crate::trust::Issuer;
use openssl::{
    hash::MessageDigest, memcmp, pkey::PKey, rand::rand_bytes, rsa::Padding, sha::Sha256,
    sign::Signer,
};
use std::io::{self, Error};
use zeroize::Zeroizing;

pub type LinkKey = Zeroizing<[u8; 16]>;
pub enum Reply {
    VerifiedCertificate(Vec<u8>),
    VerifiedDeviceKey(Vec<u8>),
    Data(Vec<u8>),
    Key(LinkKey),
    Ignore,
}

// RFC 5246 section 5, P_SHA256. DevAuthE supplies its own labels.
fn prf<const N: usize>(key: &[u8], label: &[u8], seed: &[u8]) -> io::Result<Zeroizing<[u8; N]>> {
    let secret = PKey::hmac(key)?;
    let sign = |input: &[&[u8]]| -> io::Result<Zeroizing<Vec<u8>>> {
        let mut mac = Signer::new(MessageDigest::sha256(), &secret)?;
        for segment in input {
            mac.update(segment)?;
        }
        Ok(Zeroizing::new(mac.sign_to_vec()?))
    };
    let context = [label, seed].concat();
    let mut cursor = Zeroizing::new(context.clone());
    let mut output = Zeroizing::new([0; N]);
    for chunk in output.chunks_mut(32) {
        cursor = sign(&[&cursor])?;
        let digest = sign(&[&cursor, &context])?;
        chunk.copy_from_slice(&digest[..chunk.len()]);
    }
    Ok(output)
}

#[derive(Clone, Copy, PartialEq)]
enum Version {
    V1 = 1,
    V2 = 2,
}
impl Version {
    fn hello(self) -> u8 {
        match self {
            Self::V1 => 1,
            Self::V2 => 0x21,
        }
    }
    fn host_key(self) -> u8 {
        match self {
            Self::V1 => 5,
            Self::V2 => 0x25,
        }
    }
    fn finished(self) -> u8 {
        match self {
            Self::V1 => 7,
            Self::V2 => 0x26,
        }
    }
}

enum Phase {
    HelloAck,
    PeerHello,
    Certificate(Option<Measurement>),
    DeviceKey(Credential),
    KeyAck,
    FinishedAck,
    PeerFinished,
    Complete,
}

enum Incoming<'a> {
    Ack,
    Message {
        envelope: u8,
        command: u8,
        version: u8,
        body: &'a [u8],
        record: &'a [u8],
    },
}
impl<'a> Incoming<'a> {
    fn parse(bytes: &'a [u8]) -> io::Result<Self> {
        let Some(([0, op, 0, cmd, hi, lo], payload)) = bytes.split_first_chunk::<6>() else {
            return Err(Error::other("invalid accessory authentication envelope"));
        };
        if usize::from(u16::from_be_bytes([*hi, *lo])) != payload.len() {
            return Err(Error::other("invalid authentication envelope length"));
        }
        match (*op, *cmd, payload) {
            (0xc1, 1, []) => Ok(Self::Ack),
            (0xc2, _, [command, version, hi, lo, body @ ..])
                if usize::from(u16::from_be_bytes([*hi, *lo])) == body.len() =>
            {
                Ok(Self::Message {
                    envelope: *cmd,
                    command: *command,
                    version: *version,
                    body,
                    record: payload,
                })
            }
            (0xc1, _, _) => Err(Error::other(
                "invalid accessory authentication acknowledgment",
            )),
            (0xc2, _, _) => Err(Error::other("invalid accessory authentication record")),
            _ => Err(Error::other("unknown accessory authentication response")),
        }
    }
}

pub struct Exchange {
    version: Version,
    phase: Phase,
    random: [u8; 64],
    transcript: Sha256,
    secret: Zeroizing<[u8; 48]>,
    pub(crate) fingerprint: Option<[u8; 32]>,
    pub(crate) issuer: Issuer,
}

impl Exchange {
    pub fn version(&self) -> u8 {
        self.version as u8
    }

    // A matching fragment can retire a pending read. Only receive() may
    // validate the complete message and advance the transcript.
    pub fn starts_device_hello(&self, fragment: &[u8]) -> bool {
        matches!(self.phase, Phase::PeerHello)
            && matches!(fragment, [0, 0xc2, 0, envelope, _, _, command, version, ..]
                if *envelope == self.version.hello() + 1
                    && command == envelope && *version == self.version as u8)
    }

    // Keep handshake diagnostics independent of credential and key data.
    pub fn waiting_for(&self) -> &'static str {
        match self.phase {
            Phase::HelloAck => "Hello acknowledgment",
            Phase::PeerHello => "device Hello",
            Phase::Certificate(_) => "device certificate",
            Phase::DeviceKey(_) => "signed device key",
            Phase::KeyAck => "host key acknowledgment",
            Phase::FinishedAck => "host Finished acknowledgment",
            Phase::PeerFinished => "device Finished",
            Phase::Complete => "encryption confirmation",
        }
    }

    pub fn begin() -> io::Result<(Self, Vec<u8>)> {
        let mut session = Self {
            version: Version::V1,
            phase: Phase::HelloAck,
            random: [0; 64],
            transcript: Sha256::new(),
            secret: Zeroizing::new([0; 48]),
            fingerprint: None,
            issuer: Issuer::Unknown,
        };
        let hello = session.restart()?;
        Ok((session, hello))
    }

    fn restart(&mut self) -> io::Result<Vec<u8>> {
        self.transcript = Sha256::new();
        rand_bytes(&mut self.random[..32])?;
        Ok(self.hello_message())
    }

    fn hello_message(&mut self) -> Vec<u8> {
        let mut hello = [0; 40];
        hello[..32].copy_from_slice(&self.random[..32]);
        let len = match self.version {
            Version::V1 => 40,
            Version::V2 => 36,
        };
        self.send(self.version.hello(), &hello[..len], Phase::HelloAck)
    }

    fn send(&mut self, command: u8, bytes: &[u8], next: Phase) -> Vec<u8> {
        let n = bytes.len() as u16;
        let mut packet = vec![0, 0x41, 0, command];
        packet.extend((n + 4).to_be_bytes());
        packet.extend([command, self.version as u8]);
        packet.extend(n.to_be_bytes());
        packet.extend(bytes);
        self.transcript.update(&packet[6..]);
        packet.resize(packet.len() + 8, 0);
        self.phase = next;
        packet
    }

    fn request(&mut self, command: u8, count: u16, next: Phase) -> Vec<u8> {
        let mut header = [0; 14];
        header[1] = 0x42;
        header[3] = command;
        header[4..6].copy_from_slice(&(count + 4).to_be_bytes());
        self.phase = next;
        header.to_vec()
    }

    fn ack(&mut self) -> io::Result<Reply> {
        let packet = match self.phase {
            Phase::HelloAck => self.request(
                self.version.hello() + 1,
                if self.version == Version::V1 { 80 } else { 172 },
                Phase::PeerHello,
            ),
            Phase::KeyAck => {
                let proof = self.proof(b"Host Finished")?;
                self.send(self.version.finished(), &*proof, Phase::FinishedAck)
            }
            Phase::FinishedAck => {
                self.request(self.version.finished() + 1, 64, Phase::PeerFinished)
            }
            _ => return Ok(Reply::Ignore),
        };
        Ok(Reply::Data(packet))
    }

    fn proof(&self, label: &[u8]) -> io::Result<Zeroizing<[u8; 32]>> {
        prf(&*self.secret, label, &self.transcript.clone().finish())
    }

    fn finish(&mut self, bytes: &[u8]) -> io::Result<Reply> {
        // The Windows recordings contain a 64-byte body. Only the first half
        // is the session transcript MAC; the supplemental field is unverified.
        let proof = self.proof(b"Device Finished")?;
        if bytes.len() != 64 || !memcmp::eq(&bytes[..32], &*proof) {
            return Err(Error::other("device Finished proof did not verify"));
        }
        let key = prf(
            &*self.secret,
            b"EXPORTER DAWN data channel session key for controller",
            &self.random,
        )?;
        self.phase = Phase::Complete;
        Ok(Reply::Key(key))
    }

    pub fn receive(&mut self, bytes: &[u8]) -> io::Result<Reply> {
        self.receive_with_issuers(bytes, crate::trust::issuers()?)
    }

    fn receive_with_issuers(
        &mut self,
        bytes: &[u8],
        issuers: &crate::trust::Issuers,
    ) -> io::Result<Reply> {
        let Incoming::Message {
            envelope,
            command,
            version,
            body,
            record,
        } = Incoming::parse(bytes)?
        else {
            return self.ack();
        };
        if matches!(self.phase, Phase::PeerHello)
            && self.version == Version::V1
            && (envelope, command, version, body.len()) == (0x22, 2, 2, 80)
        {
            self.version = Version::V2;
            return Ok(Reply::Data(self.restart()?));
        }
        let expected = match self.phase {
            Phase::PeerHello => self.version.hello() + 1,
            Phase::Certificate(_) => self.version.hello() + 2,
            Phase::DeviceKey(_) => 0x24,
            Phase::PeerFinished => self.version.finished() + 1,
            _ => return Ok(Reply::Ignore),
        };
        if (envelope, command) != (expected, expected) {
            return Ok(Reply::Ignore);
        }
        if version != self.version as u8 {
            return Err(Error::other("accessory authentication version mismatch"));
        }
        if matches!(self.phase, Phase::PeerFinished) {
            return self.finish(body);
        }

        let reply = match &self.phase {
            Phase::PeerHello => {
                let (measurement, limit) = match self.version {
                    Version::V1 if body.len() == 80 => (None, crate::trust::V1_CERTIFICATE_LIMIT),
                    Version::V2 => (Some(Measurement::hello(body)?), 768),
                    _ => return Err(Error::other("invalid device hello")),
                };
                self.random[32..].copy_from_slice(&body[..32]);
                self.transcript.update(record);
                return Ok(Reply::Data(self.request(
                    expected + 1,
                    limit,
                    Phase::Certificate(measurement),
                )));
            }
            Phase::Certificate(Some(measurement)) => {
                let cert = measurement.credential(body, &issuers.ipcs)?;
                self.issuer = cert.issuer;
                self.fingerprint = Some(cert.fingerprint());
                self.transcript.update(record);
                self.request(0x24, 128, Phase::DeviceKey(cert))
            }
            Phase::Certificate(None) => {
                let (key, issuer) = issuers.v1_key(body)?;
                self.issuer = issuer;
                self.fingerprint = Some(openssl::sha::sha256(&key.public_key_to_der()?));
                let public = key.rsa()?;
                let mut premaster = Zeroizing::new([0; 48]);
                rand_bytes(&mut *premaster)?;
                let mut ciphertext = vec![0; public.size() as usize];
                let used = public.public_encrypt(&*premaster, &mut ciphertext, Padding::PKCS1)?;
                self.transcript.update(record);
                self.secret = prf(&*premaster, b"Master Secret", &self.random)?;
                self.send(self.version.host_key(), &ciphertext[..used], Phase::KeyAck)
            }
            Phase::DeviceKey(cert) => {
                let key = cert.authenticate_key(self.random.first_chunk().unwrap(), body)?;
                let (public, agreement) = attestation::agreement(&key)?;
                self.transcript.update(record);
                self.secret = prf(&*agreement, b"Master Secret", &self.random)?;
                return Ok(Reply::VerifiedDeviceKey(self.send(
                    self.version.host_key(),
                    &public,
                    Phase::KeyAck,
                )));
            }
            _ => unreachable!("response already handled"),
        };
        Ok(match self.issuer {
            Issuer::Microsoft => Reply::VerifiedCertificate(reply),
            Issuer::Unknown => Reply::Data(reply),
        })
    }
}
#[cfg(test)]
mod capture;

#[cfg(test)]
pub(crate) mod synthetic;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use openssl::sha::sha256;
    pub(crate) fn client_data(command: u8, version: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0xc2, 0, command];
        out.extend(((payload.len() + 4) as u16).to_be_bytes());
        out.extend([command, version]);
        out.extend((payload.len() as u16).to_be_bytes());
        out.extend(payload);
        out
    }

    #[test]
    fn prf_matches_independent_hmac_vector() {
        let seed: Vec<_> = (0..64).collect();
        let result = prf::<48>(b"GIP test key", b"Master Secret", &seed).unwrap();
        assert_eq!(
            crate::hex(&*result),
            "1ca4f323cd4932e6389af3dfb0f83f4d537858be3bcff1036e3a5e7aed1bc8795ddde17f88eee212ebb6eb4ac655df35"
        );
    }

    #[test]
    fn v2_negotiation_requires_the_observed_envelope() -> io::Result<()> {
        let (mut exchange, _) = Exchange::begin()?;
        exchange.receive(&[0, 0xc1, 0, 1, 0, 0])?;
        let mut upgrade = client_data(0x22, 2, &[0; 80]);
        upgrade[3] = 2;
        assert!(matches!(exchange.receive(&upgrade)?, Reply::Ignore));
        upgrade[3] = 0x22;
        upgrade[6] = 2;
        let Reply::Data(hello) = exchange.receive(&upgrade)? else {
            panic!()
        };
        assert_eq!(&hello[6..10], &[0x21, 2, 0, 36]);
        exchange.receive(&[0, 0xc1, 0, 1, 0, 0])?;
        assert!(exchange.receive(&client_data(0x22, 2, &[0; 171])).is_err());
        // The issuer is not known until the IPCS response. A zero component
        // count can request that response but cannot pass pinned verification.
        let Reply::Data(request) = exchange.receive(&client_data(0x22, 2, &[0; 172]))? else {
            panic!()
        };
        assert_eq!(&request[..6], &[0, 0x42, 0, 0x23, 3, 4]);
        assert!(exchange.fingerprint.is_none());
        Ok(())
    }

    #[test]
    fn v2_transcript_proof_exports_the_expected_link_key_once() -> io::Result<()> {
        let (mut auth, _) = Exchange::begin()?;
        auth.version = Version::V2;
        auth.secret = Zeroizing::new([0xa5; 48]);
        auth.transcript = Sha256::new();
        auth.random = std::array::from_fn(|i| i as u8);
        let host_key = auth.send(0x25, &[0x55; 64], Phase::KeyAck);
        assert_eq!(&host_key[6..10], &[0x25, 2, 0, 64]);
        let ack = [0, 0xc1, 0, 1, 0, 0];
        let expected_host = prf::<32>(
            &*auth.secret,
            b"Host Finished",
            &auth.transcript.clone().finish(),
        )?;
        let Reply::Data(host_finished) = auth.receive(&ack)? else {
            panic!()
        };
        assert_eq!(&host_finished[6..10], &[0x26, 2, 0, 32]);
        assert_eq!(&host_finished[10..42], &*expected_host);
        let Reply::Data(request) = auth.receive(&ack)? else {
            panic!()
        };
        assert_eq!(&request[..6], &[0, 0x42, 0, 0x27, 0, 68]);
        let mut finished = [0; 64];
        assert!(auth.receive(&client_data(0x27, 2, &finished)).is_err());
        // Independent P_SHA256 vectors for the two transcript records above
        // (Host Pubkey and Host Finished), and the host then device nonces 0..64.
        finished[..32].copy_from_slice(&[
            0x72, 0xf1, 0x0f, 0x1a, 0xf4, 0x37, 0x46, 0x10, 0xe1, 0x9b, 0x87, 0x0b, 0x74, 0x76,
            0xbe, 0xea, 0x6c, 0x3c, 0xe9, 0x1b, 0x29, 0x78, 0x3b, 0xed, 0x34, 0x64, 0xfc, 0x40,
            0x25, 0xef, 0x79, 0xcf,
        ]);
        finished[32..].fill(0x63);
        assert!(matches!(
            auth.receive(&client_data(8, 1, &finished))?,
            Reply::Ignore
        ));
        assert!(auth.receive(&client_data(0x27, 1, &finished)).is_err());
        assert!(
            auth.receive(&client_data(0x27, 2, &finished[..32]))
                .is_err()
        );
        let packet = client_data(0x27, 2, &finished);
        let Reply::Key(key) = auth.receive(&packet)? else {
            panic!("missing v2 link key");
        };
        assert_eq!(
            *key,
            [
                0xd4, 0x39, 0xe0, 0x32, 0x8c, 0x58, 0x81, 0x40, 0x3c, 0x21, 0x9b, 0x55, 0x24, 0x51,
                0x4e, 0x4e,
            ]
        );
        assert!(matches!(auth.receive(&packet)?, Reply::Ignore));
        Ok(())
    }

    #[test]
    fn trusted_rsa_controller_proves_the_transcript_before_key_installation() -> io::Result<()> {
        let (host, device) = connect_v1()?;
        assert!(*host == *device, "peer traffic keys differ");
        Ok(())
    }

    pub(super) fn connect_v1() -> io::Result<(LinkKey, LinkKey)> {
        connect_v1_with(Issuer::Microsoft)
    }

    #[test]
    fn unfamiliar_rsa_issuer_still_requires_transcript_proof() -> io::Result<()> {
        let (host, device) = connect_v1_with(Issuer::Unknown)?;
        assert!(*host == *device);
        Ok(())
    }

    fn connect_v1_with(issuer: Issuer) -> io::Result<(LinkKey, LinkKey)> {
        let device = crate::trust::tests::v1_device(issuer)?;
        let (auth, hello) = Exchange::begin()?;
        let (mut auth, proof, device_key) = prepare_v1(auth, &hello, issuer, &device)?;
        let Reply::Key(key) = auth.receive(&proof)? else {
            panic!()
        };
        Ok((key, device_key))
    }

    // Like prepare_v2, let a simulated controller reuse its identity on
    // reconnect and send the final proof through the real session.
    pub(crate) fn prepare_v1(
        mut auth: Exchange,
        hello: &[u8],
        issuer: Issuer,
        (issuers, der, device): &(crate::trust::Issuers, Vec<u8>, PKey<openssl::pkey::Private>),
    ) -> io::Result<(Exchange, Vec<u8>, LinkKey)> {
        let mut transcript = hello[6..hello.len() - 8].to_vec();
        let mut random = hello[10..42].to_vec();
        random.extend([7; 32]);
        let ack = &[0, 0xc1, 0, 1, 0, 0];
        auth.receive(ack)?;
        let client = client_data(2, 1, &[7; 80]);
        transcript.extend(&client[6..]);
        auth.receive(&client)?;
        let credential = client_data(3, 1, der);
        transcript.extend(&credential[6..]);
        let host = if issuer == Issuer::Unknown {
            let Reply::Data(host) = auth.receive(&credential)? else {
                panic!()
            };
            host
        } else {
            assert!(auth.receive(&credential).is_err());
            assert!(auth.fingerprint.is_none());
            let Reply::VerifiedCertificate(host) =
                auth.receive_with_issuers(&credential, issuers)?
            else {
                panic!()
            };
            host
        };
        assert_eq!(auth.issuer, issuer);
        transcript.extend(&host[6..host.len() - 8]);
        assert_eq!(auth.fingerprint, Some(sha256(&device.public_key_to_der()?)));
        let rsa = device.rsa()?;
        let mut clear = Zeroizing::new(vec![0; rsa.size() as usize]);
        let len = rsa.private_decrypt(&host[10..host.len() - 8], &mut clear, Padding::PKCS1)?;
        assert_eq!(len, 48);
        let secret = prf::<48>(&clear[..len], b"Master Secret", &random)?;
        let Reply::Data(finish) = auth.receive(ack)? else {
            panic!()
        };
        assert_eq!(
            &finish[10..42],
            &*prf::<32>(&*secret, b"Host Finished", &sha256(&transcript))?
        );
        transcript.extend(&finish[6..finish.len() - 8]);
        auth.receive(ack)?;
        let mut proof = [0; 64];
        assert!(auth.receive(&client_data(8, 1, &proof)).is_err());
        proof[..32].copy_from_slice(&*prf::<32>(
            &*secret,
            b"Device Finished",
            &sha256(&transcript),
        )?);
        let device_key = prf(
            &*secret,
            b"EXPORTER DAWN data channel session key for controller",
            &random,
        )?;
        Ok((auth, client_data(8, 1, &proof), device_key))
    }
}
