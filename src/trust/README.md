# Controller verification keys

Xax uses the public keys in [pins.rs](pins.rs) for both Xbox receivers and supplemental Wi-Fi. No issuer certificate, Windows driver or system trust store is needed. Controllers still send their own credentials. A successful signature check alone cannot establish a session. The controller must also prove possession of its device key, and a reconnect must match its saved bond.

## Trust on first use

Only an explicit pairing invitation can enroll a new device. For an unfamiliar issuer, Xax completes the encrypted handshake and validates protected primary metadata, then waits for a [user decision](../../README.md#uncertified-devices). Xax trusts only the approved device key. The issuer gains no authority to enroll other devices.

Both protocols require a well-formed credential, a valid device key and a valid Finished proof. A device that claims a pinned Microsoft issuer must pass every check for that issuer. A failed check ends the exchange without offering approval.

For **unknown issuers only**, the following exceptions apply.

- **GIP v1** accepts an RSA-2048 device certificate without Microsoft's accessory purpose or a key usage extension. An explicit key usage must allow key encipherment and exclude certificate signing. Xax rejects incompatible purposes such as a TLS-only certificate. Expiration produces a driver log warning. Certificates with a future start date or an invalid date range still fail.
- **GIP v2** treats IPCS issuer ID zero as unknown. The device may omit boot components or report a digest that differs from Microsoft's calculation. The fixed-size Hello can hold at most three components. Xax always verifies the device's signature over the reported digest, fresh session public key and host challenge.

The bond records the issuer classification, key fingerprint, protocol version and vendor/product identifiers. Only a matching bond may reconnect outside pairing. A new bond resets device preferences, including Chatpad permission. Existing records without an issuer field came from the Microsoft-only verifier. Public status uses random request IDs and omits key fingerprints and radio addresses.

## GIP v1

The five RSA-2048 moduli and shared exponent 65537 identify Xbox Accessories Class Prod CA 001–005 in order. The class and subclass numbers let Xax match each signed issuer name to its key. For these issuers, Xax checks the controller certificate's signature, dates, key usage, accessory purpose and extension constraints. Issuer pins stay valid until a code change replaces or removes them. The expiry dates of the former CA certificates no longer govern pairing.

The RSA parameters come from Xax's previous local trust bundle. Its five issuer certificates were originally sourced from Microsoft `devauthe.sys` build `2FB8C01A15000` (SHA-256 `d6530f4b70fdfb0505696aadafb2c0686de6029186373505547509d48f0d24d9`). Their signatures were checked against the Poseidon Accessory Authentication PCA 2013 and Microsoft IEB Services RSA Root 2013 chain.

## GIP v2

IPCS issuer 1 uses the P-256 public point encoded as 32 bytes each for X and Y, big-endian. The point was independently derived from the signed controller records in the [Xbox One S](https://github.com/medusalix/xow/issues/5) and [Elite Series 2](https://github.com/medusalix/xow/issues/47) Windows recordings. The two signatures over the first 192 bytes of each IPCS record identified one common verification point. It matched the previous Xax key. The [capture tests](../security/capture.rs) check both the issuer signature and the device's signature over the session challenge and measured boot data.

## Checking changes

Run `cargo test --locked --bin xax -- trust:: attestation:: security::`. See [TEST.md](../../TEST.md#controller-authentication) for tests with real credentials. Keep captures and source certificates out of the repository.

Before opening the radio, Xax checks a SHA-256 digest over the issuer parameters. In issuer order, hash the class byte, subclass byte and DER SubjectPublicKeyInfo of each RSA key, then append the 64 IPCS coordinate bytes to the same hash. Verify the source and controller compatibility of any replacement key before updating the digest in [trust.rs](../trust.rs).
