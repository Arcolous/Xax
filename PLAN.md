# Xax development plan

The first release should let two people play a local multiplayer game through one Xbox Wireless Adapter. Either player should be able to join, turn off their controller and reconnect while the other keeps playing. Start with the original dongle, then repeat the same tests on the slim v2 adapter. The [hardware checklist](README.md#hardware-checklist) tracks which devices have had a physical test.

## Where things stand

The original dongle and one Xbox One controller have passed cold starts, reconnects after a driver restart, and unplugging and moving the dongle to another port. On a warm reconnect, Xax verified the controller's certificate, enabled wireless encryption and delivered input to Linux. The pairing light blinked when the dongle button was pressed and returned to solid when the window closed. The connected pad kept sending input throughout. The left and right grip and trigger motors have each been felt separately.

The Linux integration tests cover two virtual gamepads with independent input and rumble. Other tests exercise wheel and stick reports, Chatpad keystrokes, headset audio through PipeWire, and battery updates through UPower. Simultaneous wireless play and physical accessory behavior are still open.

## Slim wireless adapter

The slim model (USB `045e:02fe`) uses its own pinned Microsoft image and the shared MT76 radio and GIP session. In the model 1790 Windows capture, the cold loader uploads the instruction body, then the data section, then the first 64 instruction bytes at address `0x80000`. Xax follows that order. A restart with a firmware DMA destination still in the address register repeats the upload. A running image takes the warm-reset path. [Slim adapter tests](src/radio/synthetic_slim.rs) · [Firmware catalog](packaging/firmware.list)

`cargo test --release --locked synthetic_slim` runs offline with synthetic firmware. It exercises USB discovery, interrupted upload, warm reset, factory MAC correction and channel selection. The production session processes pairing, reconnect and unplug over simulated USB endpoints. Synthetic controller frames exercise pairing, association, announcement and the GIP identification request. A separate radio test checks key writes and protected rumble addressing for eight controller slots.

The [USB regression tests](src/radio/synthetic_slim/contract.rs) compare cold and warm sessions on all four product IDs against SHA-256 fingerprints from Xax before the radio rewrite. Each session uses synthetic firmware and keys, cycles through all channels and exercises 16 controller slots. The [calibration tests](src/radio/calibration.rs) compare oscillator trim and channel power across every pair of input bytes. These checks measure compatibility with Xax. The separate Windows replay checks the hardware recording.

To check the register excerpts, firmware blocks and DMA destinations against a local copy of the slim adapter recording, set `XAX_TEST_GIP_V2_CAPTURE` to the matching PCAPNG file and run the command below. It reads `/usr/lib/firmware/xax/02fe.bin` by default. Set `XAX_TEST_SLIM_FIRMWARE` to use another copy of the catalog image.

```sh
cargo test --release --locked compare_firmware_transfers_with_windows -- --ignored
```

Physical checks still include pairing by button, LED behavior, radio range, sustained multiplayer input and rumble, and reconnect after USB replug or system suspend.

## Testing two controllers

Two original Xbox One controllers had independent input and rumble on one original adapter. Either could reconnect while the other stayed responsive.

1. Start a two-player game with one controller connected. Keep moving its stick while a second player pairs using the dongle button. Check that the first player stays in control and the second gets a separate gamepad.
2. Hold different buttons on each pad, then send rumble to each in turn. Check which player receives each input and which controller actually vibrates.
3. Turn one pad off during rumble. Keep playing on the other, then wake the first and rejoin. Swap roles and repeat with two controllers of the same model to catch routing mistakes.
4. Finish a game session and check for stuck buttons, duplicate gamepads or a player losing input. Watch the dongle light when a player joins, leaves, or lets the pairing window expire. It should blink during pairing, stay solid with a player connected and go dark after the last player leaves and pairing closes.

Once two players can do this reliably, repeat with four controllers and then eight. Record the largest group that actually played together.

## Reconnects and installation

- The original adapter and original Xbox One controller passed a physical suspend test. Xax armed wireless wake before ACPI S3 sleep. The tester woke the PC with the Xbox button, and Xax delivered encrypted controller input five seconds after the adapter resumed. Repeat on the slim and integrated receivers and on systems using suspend-to-idle.
- Test boot with the dongle already plugged in and with it absent. Check that a bonded pad reconnects without pressing either pairing button.
- Unplug the dongle during firmware upload and during play. Check that Xax removes the old gamepads and resumes watching. Exercise a firmware upload that causes the dongle to reappear as a new USB device.
- Test handing the adapter back to the previous kernel driver after stopping Xax, including an interrupted startup. Check coexistence with a Wi-Fi adapter that also uses `mt76x2u`.
- Test the installed udev rule and systemd service across distributions, including systems that load the Wi-Fi module early in boot. Check hardware behavior during upgrades and removal with multiple adapters attached.

## More controllers and accessories

Xax should recognize standard GIP functions from the capabilities a device advertises. When an accessory also advertises a vendor-specific function, its standard controls and other players' devices should keep working. Test new and unfamiliar device IDs, lost or reordered packets, disconnects during setup, and accessories attached after the controller starts sending input. [Microsoft GIP specification](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/e7c90904-5e21-426e-b9ad-d82adeee0dbc)

- **Controllers and receivers** — Work through the README checklist. Compare buttons, sticks, triggers and feedback in `evtest` and in a game. Check Share on Series controllers, paddles on Elite models and external switches on the Adaptive Controller. Test the integrated receivers with their matching firmware. Wired USB is a later transport.
- **Power and battery** — Check battery removal, charging and low-battery reports on a real controller. Finish controller light and power-off controls.
- **Keyboard and audio** — Type on an Xbox One Chatpad during play. With a headset attached, check playback, microphone, mute and game/chat balance. Test unplugging during a stream and check that audio stays with the right player when a second controller joins.
- **Wheels and sticks** — Check steering, pedals and physical force feedback on a wheel. Try flight-stick LEDs, arcade-stick buttons and any advertised vibration.
- **GIP v2 encrypted input** — Xax verifies the IPCS credential, boot digest and signed ephemeral key. It requires a 64-byte Device Finished and validates its first 32 bytes against the session transcript before exporting the link key. The supplemental 32 bytes remain unverified. While waiting for the radio confirmation, Xax can repeat the same completion message up to three times within four seconds. Input starts after the complete four-byte confirmation observed in both Windows captures. Physical v2 pairing, reconnects and rumble still need testing. [Recording fingerprints and fixtures](#windows-usb-test-fixtures)

The default tests use locally generated credentials. For a recorded exchange, provision the verified trust bundle as described in the README and set the environment variable in the table below to the matching local PCAPNG. Run `cargo test --release --locked production_v2_attestation_capture -- --ignored` for Elite Series 2 or `cargo test --release --locked one_s_v2_capture -- --ignored` for One S. Each replay checks the host completion and radio confirmation, rejects the recorded Finished in a fresh ECDH session, then exercises key export using a transcript proof computed for that test session. The One S replay also decodes protected A-button and stick reports using the controller's advertised metadata.

### Windows USB test fixtures

All four adapters apply the same [65 register settings](src/registers.rs) in the order observed on Windows, including the repeated write. The default suite checks the SHA-256 of the simulated address/value stream. The optional slim replay compares each write with its original packet and checks the fingerprints of the pairing and discovery transfers. Xax groups the writes before oscillator trim. Physical verification of the new order is pending.

If you have the two original 588-byte public handshake excerpts, put `one-s-attestation.bin` and `elite-2-attestation.bin` in `.xax-local/fixtures/gip-v2/` and run `cargo test --locked recorded_v2_controllers -- --ignored` to check both signatures and reject swapped challenges. The full replays require no separate excerpts.

For the optional full replays, use local, uncompressed recordings matching these SHA-256 fingerprints.

| Adapter and controller | Recorded by | Environment variable | PCAPNG SHA-256 |
|---|---|---|---|
| Original adapter and Xbox One S | Der-Eddy | `XAX_TEST_GIP_ONE_S_CAPTURE` | `9cdb87a6d86375ab3a1cb915ec32c0aada83d0329c2ad6faf051500508224120` |
| Slim adapter and Elite Series 2 | WernerAUT | `XAX_TEST_GIP_V2_CAPTURE` | `b86b021b9f214be3bd32b93306995e6a37aa05726d32de6859140a082903e9a7` |

### Synthetic v2 controllers

Run `cargo test --release --locked synthetic_v2` for the hardware-free tests. A simulated peer uses a test issuer and a fresh P-256 keypair. It verifies Host Finished against its own transcript and derives its traffic key independently from Xax. The peer sends software-encrypted AES-CCM reports through a simulated MT76 receive descriptor. The tests check key isolation between simultaneous sessions, rejection of damaged authentication tags, and button, stick and trigger events. The production driver always uses the pinned Microsoft issuer.

| Controller profile | Fixture and controls exercised |
|---|---|
| Xbox One S, firmware 3.1.1221.0 | Generated metadata and a standard 14-byte report. |
| Xbox Elite Series 2, firmware 4.8.1908.0 | Generated metadata and a 50-byte synthetic report with standard controls and the advertised function map. Independent rear-paddle events and profile switching remain open. |
| Xbox Series X and S, synthetic profiles | Xax builds the 32-byte Share report from Microsoft’s published layout and tests a 44-byte variant with vendor data and an eight-byte timestamp. Firmware values 5.13 and 5.23 are test inputs. A raw Series controller capture is still needed to confirm the metadata for those releases. [Microsoft Share report and metadata](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/4a57f35e-8e41-4454-aa03-56ca79b30a5e) |

The same suite includes hypothetical v2 wheel, flight-stick and arcade-stick devices. Their advertised configurations drive steering, throttle and stick-axis decoding. For Linux integration, run `cargo test --release --locked linux_synthetic_v2_gamepads -- --ignored` with access to uinput and evdev. It checks all four controller profiles for kernel-delivered key events, rumble capability and GIP vibration command formatting. Radio pairing, physical motors and firmware-specific timing still require hardware.

## Reporting a hardware test

Include the adapter and controller models or IDs, firmware version if known, what you tried, and what you saw, heard or felt. For multiplayer, include the number of physical controllers. Update the README checklist when a device has been tried and note any features that failed.
