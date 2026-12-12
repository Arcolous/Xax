# Testing Xax

## Hardware test specification

Use one wireless adapter and two physical controllers. Label the controllers A and B so you can follow each one across reconnects. The [hardware checklist](README.md#hardware-checklist) tracks coverage by model.

### Setup

Start Xax and identify the adapter with `xax probe`. Have `evtest` and a game or tool that can send rumble to a selected controller ready. Use `xax status` to find the current slot and input event number for each controller. After a reconnect, check the mapping again and reopen `evtest` if the event device changed.

### Test cases

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Startup and pairing | Plug in the adapter. Run `xax pair --wait` and press A’s pairing button. Leave the controls at rest. Repeat for B. | The pairing light blinks during discovery. Both commands succeed with the controls at rest. Each slot shows an encrypted connection, a distinct event device and at least one report in `xax status --json`. |
| Input and rumble isolation | Open each gamepad in a separate `evtest` terminal. Hold a button on A while moving a stick on B, then release and swap roles. Send rumble to A and B in turn. | Each terminal shows its own controller’s actions, including the button release. Only the selected controller vibrates. |
| Input latency under load | Run `xax status 1 --watch` and `xax status 2 --watch`. Move both sticks continuously until each slot shows 256 driver delay samples. Tap buttons rapidly on both pads and repeat with rumble active. | Both slots keep reporting and each press and release reaches the correct event device. Record p50, p95 and maximum driver delay for each slot with and without rumble. Compare repeated runs on the same hardware and workload. Exclude idle gaps from the comparison. |
| Reconnect during play | Turn A off during rumble while continuing to play on B. Wake A and repeat with the roles reversed. | The other player keeps control throughout. The returning controller works without pairing again. Two gamepads remain active, with no stuck input or rumble. |
| Interrupted reconnect | Keep playing on B. Wake A, briefly interrupt its power during identification or authentication, then wake it again. Watch `xax status --watch` and the service log. | A completes encrypted discovery and delivers fresh input without pairing again. B keeps its event device and continues reporting input. The adapter does not reset. |
| Wireless diagnostics | Run `xax status 1 --watch` and `xax status 2 --watch` in separate terminals during play. Leave the sticks at rest, move them, then reconnect the first pad and check both slots again. | Report timing follows delivered input independently of activity. The returning controller shows the disconnect reason, one more reconnect and an input gap after input resumes. The second controller keeps its own history. The diagnostic commands leave both input devices alone. |
| Driver and USB recovery | With both controllers paired, run the [warm restart test](#physical-warm-restart) with one controller awake. Then move the adapter to another USB port and wake both controllers. | The restart test passes. After the port change, both controllers reconnect and deliver independent input without pairing again. |
| Suspend and resume | Record the host’s sleep mode and suspend with a paired controller connected. Press the Xbox button. If the host stays asleep, resume it manually and still check input. | Record wake and reconnect separately. Wake passes if the Xbox button wakes the host. Reconnect passes if fresh encrypted input arrives after resume without pairing again. Record the time to first input. |

For controllers that report battery status, check the reading for each slot after reconnect. To check the individual trigger motors, follow the [foreground testing procedure](README.md#foreground-testing).

### Multiplayer session

For this run, start with A paired and B unpaired. Start a local game with A, pair B during play and finish a full two-player session. Check that each player keeps control of their character through the reconnect case above. Record the game, session length and any player reassignment. Repeat on the slim adapter. For four- and eight-controller runs, record the actual player count and check input and rumble for each player.

Record each case as passed, failed or skipped for the hardware used. Give the reason for a skip and include the [run details](#recording-a-result) with any failure.

## Running the tests

From the repository root on Linux, use the pinned Rust toolchain with `pkg-config` and the OpenSSL development headers. The default suite runs without an adapter and simulates multiplayer reconnects and battery updates.

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

| Focus | Command | Requirements |
| --- | --- | --- |
| Virtual gamepad names, input isolation and Elite Series 2 split input | `cargo test --locked --bin xax -- --ignored linux_two_gamepads linux_elite_series_2_split_input` | Access to `/dev/uinput` and input event devices |
| Installer, removal and SteamOS migration | `bash tests/installation.sh` | Bubblewrap with user namespaces, bsdtar and rsync |
| Headset playback, capture and mixing | `bash tests/headset-audio.sh` | PipeWire, pw-cat, pw-link, WirePlumber 0.5+ and dbus-daemon |

### Physical warm restart

Pair one controller with this version of Xax under the test account. Stop the driver, leave the adapter plugged in and wake the controller. The test needs exclusive USB access and access to `/dev/uinput`. Replace `PORT` with the port from `xax probe`.

```sh
XAX_TEST_PORT=PORT cargo test --release --locked --test warm_restart -- --ignored --nocapture
```

Move a stick during each of the five restart cycles. Each cycle passes when encrypted input returns after a warm reset and the adapter keeps its USB device number.

### Windows capture tests

Set the variable for the recording to its uncompressed PCAPNG path and install the [verified trust bundle](README.md#firmware-and-offline-installation). Run `cargo test --release --locked FILTER -- --ignored` using the matching filter.

| Recording | Variable | Filter |
| --- | --- | --- |
| Original adapter and Xbox One S (Der-Eddy) | `XAX_TEST_GIP_ONE_S_CAPTURE` | `one_s_v2_capture` |
| Slim adapter and Elite Series 2 (WernerAUT) | `XAX_TEST_GIP_V2_CAPTURE` | `production_v2_attestation_capture` |

## Recording a result

Include the Xax version or commit, kernel version, adapter model, controller models and firmware versions if available. Note how many controllers were connected, what you did, what you expected and what happened. For intermittent failures, include how often they occurred and the matching lines from `journalctl -b -u 'xax@*.service'`.
