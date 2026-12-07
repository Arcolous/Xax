# Xax development plan

The next milestone is a full two-player game session on the original Xbox Wireless Adapter, then the same test on the slim adapter. The [hardware checklist](README.md#hardware-checklist) tracks physical tests by model.

## Verified on original hardware

- Two original Xbox One controllers delivered independent input and rumble on one adapter. Either could reconnect while the other stayed responsive.
- Cold starts, driver restarts and moving the adapter between USB ports worked. Tests also confirmed the pairing light, encrypted input, battery reporting and each grip and trigger motor.
- The Xbox button woke one PC from ACPI S3 sleep. Encrypted input resumed five seconds after the adapter woke.

## Next hardware tests

1. **Multiplayer** — Pair a second controller during play. Check input and rumble for each player. Turn one controller off during rumble, reconnect it and swap roles. Finish the session without stuck buttons, duplicate devices or interruptions to the other player. Then try four and eight controllers.
2. **Slim and integrated adapters** — Check cold startup, pairing, LEDs, range, sustained multiplayer, USB replug and resume. The slim adapter has simulated USB tests and a Windows recording. Both integrated receivers have simulated USB tests.
3. **Sleep and recovery** — Suspend during play, press the Xbox button and check for fresh input without pairing again. If wake fails, resume manually and test reconnect separately. Repeat on suspend-to-idle systems. Test unplugging during firmware upload and play.
4. **Installation** — Test boot with and without the adapter, kernel driver handoff, coexistence with `mt76x2u` Wi-Fi devices and upgrades or removal with multiple adapters. Verify SteamOS updates on a Steam Deck.
5. **Controllers and accessories** — Test GIP v2 pairing, reconnects and rumble. Check Series Share, Elite paddles and profiles, Adaptive switches, battery changes and charging. Test Chatpad input, headset routing and mixer controls during multiplayer, wheel force feedback and stick controls.

Record the models, firmware versions, player count, steps and results. Update the checklist and note any failures.

## Open development work

- Confirm Series controller metadata with a USB recording. The 5.13 and 5.23 profiles use synthetic data.
- Investigate the supplemental 32 bytes of the GIP v2 Device Finished message. [Xax verifies the first 32 bytes](src/security.rs) against the session transcript.
- Add user controls for controller lighting and power-off. Wired USB support is a later goal.

## Test guide

Start with the [standard checks](README.md#running-the-tests). The default suite checks that failed connections release player slots and covers suspend and resume. Use the commands below for focused checks.

| Focus | Command |
| --- | --- |
| Firmware upload, pairing, reconnects and radio commands | `cargo test --locked synthetic_slim` |
| Elite Series 1 authentication, controls, paddles, Guide, battery, lighting, rumble and reconnects | `cargo test --locked original_elite` |
| Encrypted One S, Elite Series 2 and Series input, including key isolation | `cargo test --locked synthetic_v2` |
| Package and Rust selection | `bash tests/dependencies.sh && bash tests/toolchain.sh` |
| Installation, removal and SteamOS migrations (Bubblewrap, bsdtar, rsync) | `bash tests/installation.sh` |
| Headset playback, capture and mixing (PipeWire, pw-cat, pw-link, WirePlumber 0.5+, dbus-daemon) | `bash tests/headset-audio.sh` |

For Linux integration tests, run `cargo test --locked linux_ -- --ignored` with access to `/dev/uinput`, `/dev/uhid`, input event devices and a PipeWire session. Install `upower`, `pw-cat` and `pw-link`.

For a physical warm restart, first pair the controller with this version of Xax under the account that will run the test. Stop the driver, leave the adapter plugged in and wake the paired controller. Replace `PORT` with the port from `xax probe` and move a stick during each cycle.

```sh
XAX_TEST_PORT=PORT cargo test --release --locked --test warm_restart -- --ignored --nocapture
```

### Windows USB test fixtures

Use the [verified trust bundle](README.md#firmware-and-offline-installation). Set the corresponding variable to the local, uncompressed PCAPNG file.

| Adapter and controller | Recorded by | Environment variable | PCAPNG SHA-256 |
|---|---|---|---|
| Original adapter and Xbox One S | Der-Eddy | `XAX_TEST_GIP_ONE_S_CAPTURE` | `9cdb87a6d86375ab3a1cb915ec32c0aada83d0329c2ad6faf051500508224120` |
| Slim adapter and Elite Series 2 | WernerAUT | `XAX_TEST_GIP_V2_CAPTURE` | `b86b021b9f214be3bd32b93306995e6a37aa05726d32de6859140a082903e9a7` |

Run `cargo test --release --locked FILTER -- --ignored` with the appropriate filter.

| Filter | Required inputs |
| --- | --- |
| `pinned_bundle_contains_expected_issuers` | Trust bundle only |
| `one_s_v2_capture` | One S recording and trust bundle |
| `production_v2_attestation_capture` | Elite Series 2 recording and trust bundle |
| `compare_firmware_transfers_with_windows` | Slim adapter recording and `/usr/lib/firmware/xax/02fe.bin` or the image specified by `XAX_TEST_SLIM_FIRMWARE` |
| `recorded_v2_controllers` | Trust bundle and both 588-byte excerpts, `one-s-attestation.bin` and `elite-2-attestation.bin`, in `.xax-local/fixtures/gip-v2/` |
| `recorded_v2_metadata` | One S and Elite Series 2 metadata excerpts, `one-s-3.1.bin` and `elite-2-4.8.bin`, in `.xax-local/fixtures/gip-v2/`. The test uses these descriptors with simulated credentials for enrollment and reconnect. |
