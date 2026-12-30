# Testing Xax

[Guided diagnostics](#guided-wi-fi-diagnostics) · [Automated tests](#running-the-tests) · [Hardware checklist](#hardware-test-specification) · [Wi-Fi tests](#wi-fi-card-tests) · [Sleep and wake](#sleep-and-wake) · [Report a result](#recording-a-result)

## Guided Wi-Fi diagnostics

Start with the [README walkthrough](README.md#diagnose-a-wi-fi-card-or-xbox-receiver) for either an Xbox receiver or a computer card. To run from a checkout, substitute `./target/release/xax` for `xax`. Run as your regular user. Terminal reports default to the current directory. Use `--output FILE` to choose a new file.

**Active tests can disrupt Wi-Fi even after exit.** Keep independent access. Close games, stop foreground sessions and turn off controllers. Leave the target receiver plugged in or unplug all Xbox receivers for a computer card test. Xax asks before using sudo. Without a terminal or with `--report-only`, it skips active tests.

```sh
xax wifi diagnose
```

| Choose | What to do |
| --- | --- |
| **1** Saved controller | Turn on the requested controller without pressing sync. |
| **2** Pair | Use this even if the first controller has never connected. Turn it on, hold sync until rapid flashing and follow any [restart or sync prompt](WIFI.md#pair-and-check-input). Pairing can replace its previous association. |
| **3** Radio only | Leave controllers off. This checks radio setup with pairing closed. |

Follow the **`>>>` prompts**. For a controller test, keep the sticks still through authentication unless prompted for input. Circle them for at least 12 seconds, release everything for at least 12 seconds, move again for four seconds and release. If enabled, expect pulses in the left grip, right grip, left trigger and right trigger, in that order. Repeat on the same controller when the reconnect trial starts.

Press Ctrl-C to stop and allow cleanup. Diagnostics temporarily stops only an idle service and tries to restore the service and station settings afterward. A busy service blocks the test. A reception stall or failed cleanup prevents automatic restart. [Check Wi-Fi](WIFI.md#checking-the-link) before restarting.

### What the suite compares

A pass requires sustained movement, rest, renewed movement and release on one connection. A two-second gap in changes restarts the movement interval. Missing movement or release within a phase’s 20-second limit is inconclusive. A disconnect during the exercise fails the trial. A controller can stay silent at rest.

- **Computer card.** A connected card uses shared mode. A disconnected one uses dedicated mode. Xax can compare interface roles, bands, pairing replies, rates and delivery methods, up to six attempts per stage. It can offer to save verified settings after the same controller reconnects with encrypted input and, when sharing, Wi-Fi reception on both runs. Press Enter to keep only the report.
- **Xbox receiver.** Active trials require a working `mt76x2u` interface. With capture, controller trials normally compare channels 1 and 36 or other permitted channels on opposite bands, even after success. Xax never rebinds a driver or uploads firmware for diagnostics.

### Wireless capture

Use `--capture` or press **c** before selecting a test. Substitute your port from `xax probe` or your card’s interface name.

```sh
xax wifi diagnose --port 1-2 --channel 1 --capture
xax wifi diagnose wlan0 --capture
```

`--channel` selects the first permitted receiver trial without changing the saved preference. The guide offers a second radio to observe transmissions independently. If none is available, type **y** to continue locally. A local transmit copy shows what Linux reported. Only a controller response can confirm that it acted on a message.

For a session **already running** with this version of Xax, use a separate monitor-capable card to observe up to 60 seconds. Reproduce the problem during that window.

```sh
xax wifi diagnose --port 1-2 --observer wlan1
xax wifi diagnose wlan0 --observer wlan1
```

- Prefer an idle observer. Confirm with `y`. During guided tests Xax can pause its automatic connections for up to ten minutes.
- **Typing `takeover` disconnects the named observer card. SSH, VPN and internet access can drop.** A connected observer needs NetworkManager and `nmcli` 1.58+ and a profile Xax can reactivate. Enter or `y` declines. Restoration begins within 60 seconds. Check the connection afterward and reconnect manually if needed.
- For an optional direct USB comparison, start your own [direct USB session](README.md#foreground-testing) and promptly run `xax wifi diagnose --port 1-2 --capture` without `--channel`. Direct USB has no local Linux monitor. Without a second card, use the session-only report.

A single capture ends in `.pcap`. Simultaneous `local` and `observer` streams use `.pcapng`. Xax saves up to 8 MiB of selected headers with relative times and replacement addresses. All controllers share one alias, so use one at a time. Packet bodies, credentials and input values are excluded. Timing, signal and lengths can reveal activity. [Review files before sharing](#recording-a-result).

#### Slim receiver timing test

Compare the same slim receiver (`045e:02fe`) and Elite Series 1 (`045e:02e3`) with and without a one-poll delay after the encryption reply. Use the actual port and a permitted channel.

```sh
sudo env XAX_WIFI_DEFER_ELITE=0 ./target/release/xax wifi diagnose --port 1-2 --channel 1 --capture
sudo env XAX_WIFI_DEFER_ELITE=1 ./target/release/xax wifi diagnose --port 1-2 --channel 1 --capture
```

Compare initial connections separately from reconnects. Repeat in reverse order. In verbose replay look for `protected_setup.deferred_poll`, `padded_failure`, a `negative_ack_retry`, the first fresh protected frame and sustained input. See [receiver diagnostics](WIFI.md#diagnose-a-receiver-connection).

### Calibrate a computer Wi-Fi card

Use one controller, no Xbox receiver and an independent connection. Calibration can interrupt Wi-Fi. It excludes Xbox receivers, MT7922 and Intel PCI `8086:43f0`.

```sh
xax wifi calibrate wlan0 --output calibration.jsonl
xax wifi replay calibration.jsonl --verbose
```

1. Choose a saved controller or pair one. Pairing saves the association even if you decline to save timing preferences.
2. Keep moving the sticks and tapping buttons for up to 32 seconds. With host replies, Xax compares 62, 30 and 94 ms intervals and gameplay rates. With driver-managed replies it checks only setup and reconnect.
3. Reconnect the same controller and move again if prompted. Answer **y** to save verified settings for this controller, card and mode. Enter leaves preferences unchanged.

Use `pacing` events to compare wake gaps, driver delay, input counts and acknowledgments. Missing feedback leaves delivery unknown. For physical button latency use the [external timing test](WIFI.md#acceptance-tests).

### Replay a submission

```sh
xax wifi replay FILE
xax wifi replay FILE --verbose
xax wifi replay WIFI_REPORT --compare USB_REPORT
```

Replay works offline without sudo or hardware and never saves settings. Compare first pairing, saved connection and reconnect separately. Verbose replay shows timed steps, recorded settings, current choices and the first incomplete check. A partial file is readable through its last complete line.

For a pairing failure, follow `request`, `submitted` and `status` through association, authentication, approval and input. Check `resync` for a requested retry. For a failure after `encryption_reply`, follow [protected setup](WIFI.md#diagnose-a-receiver-connection) and check capture coverage, omissions and socket drops before interpreting missing frames.

Use `--compare` with reports from the same receiver and controller. It compares time from encryption reply submission to input only on channels where both sessions submitted that reply. If necessary, repeat the Linux test with `--port PORT --channel N --capture` on a common permitted channel. Replay cannot verify device identity or reproduce radio conditions.

## Running the tests

From the repository root on Linux, use the pinned Rust toolchain with `pkg-config` and the OpenSSL development headers. The default suite runs without an adapter and simulates multiplayer reconnects and battery updates.

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

To run a subset, append one or more filters after `cargo test --locked --bin xax --`. Use `cargo test --locked -- --list` to find names. The [CI workflow](.github/workflows/ci.yml) lists the full build and platform checks.

| Focus | Filters |
| --- | --- |
| Pairing, input, rest and return | `guided_input_requires guided_pairing_and_reconnect extended_gamepad` |
| Elite paddles and split input | `elite_main_and_split synthetic_elite_paddle` |
| USB removal and stalled setup | `receiver_removal_requires security_request_retries stalled_incoming_fragment idle_poll_ack` |
| Slim receiver and protected metadata | `slim_monitor slim_elite_late_miss encryption_feedback metadata_retry::` |
| Polls without Hello and timing recovery | `pre_hello generic_poll_recovery return_timing wifi::profiles::tests` |
| Shared reception and separate channels | `interface::health::tests audio_split_busy audio_split_scan monitored_split_` |
| Multiplayer replies, hotplug and rumble | `reply_routing headset_hotplug motor_renewal shared_xbox_one_input` |
| Accessory power and audio | `accessory_power keep_awake idle_audio playback_catches_up microphone_stall` |

### Linux integration tests

Run only the checks that match your setup. Some ignored tests need physical devices, private fixtures or a disposable VM.

| Check | Command | Requirements |
| --- | --- | --- |
| Dependency selection and Rust setup | `bash tests/dependencies.sh` and `bash tests/toolchain.sh` | Uses temporary directories and simulated installers |
| Install, upgrade, SteamOS migration and removal | `bash tests/installation.sh` | Bubblewrap, user namespaces and rsync |
| Tray and Wi-Fi service | `bash tests/tray.sh` and `bash tests/wifi-toggle.sh` | Bubblewrap, user and network namespaces, systemd tools, dbus-run-session, Python 3 with D-Bus and GLib |
| Status sockets and CLI | `cargo test --locked linux_status -- --ignored` | Linux abstract Unix sockets |
| Notifications and approvals | `cargo test --locked --test notifications -- --ignored` | Regular user, dbus-daemon and action-capable `/usr/bin/notify-send` |
| Headset playback, capture and mixer | `bash tests/headset-audio.sh` | PipeWire with pipe-tunnel, `pw-cli` with `--monitor`, `pw-dump`, `pw-link`, WirePlumber 0.5+ and dbus-daemon |
| Virtual gamepads, handoff and Elite paddles | `cargo test --locked --bin xax -- --ignored linux_two_gamepads linux_gamepad_reader_survives_handoff linux_elite_series_2_split_input` | Write access to `/dev/uinput` and read access to input event devices |
| Packet filters, monitor writes and timestamps | `cargo test --locked --bin xax -- --ignored linux_wifi_filter linux_wifi_observer` | Linux sockets, no radio required |

### Simulated Wi-Fi radios

With Cargo dependencies cached, run the following from the checkout. The pairing and isolation scripts need Python 3. The wake simulation also needs a C compiler.

```sh
bash tests/wifi-hwsim.sh --check
bash tests/wifi-pair.sh --check
bash tests/wifi-isolate.sh --check
bash tests/wake-listener.sh --check
```

The first command runs the Wi-Fi unit tests. The others focus on release-build pairing, shared interface behavior and the receiver wake listener. When changing [card selection](src/session/wifi/hardware.rs), test the target, a similar unaffected device and missing capabilities. Keep device matches in the [vendor modules](src/session/wifi/hardware/).

To test real Linux packet sockets without a radio, run the following as a regular user with user namespaces and `ip` available. The test sends synthetic polls on private loopback, deliberately fills a small receive queue and checks timestamps, drop counts and counter reset. It refuses to run with other interfaces present.

```sh
unshare --user --map-root-user --net bash -ec '
    ip link set dev lo up
    cargo test --offline --locked --bin xax -- --ignored linux_wifi_packet_statistics
'
```

Inside a **disposable Linux VM** with no wireless hardware, no active NetworkManager and no existing simulator, run `bash tests/wifi-hwsim.sh --vm` as a regular user. The guest needs the build dependencies, Python 3, sudo, `iw`, `ip`, `hostapd`, `timeout`, `modprobe` and the kernel's `mac80211_hwsim` and `dummy` modules. The script builds Xax before using sudo. For a minimal guest, copy both executables into it and run `bash tests/wifi-hwsim.sh --vm PATH_TO_XAX PATH_TO_TEST_BINARY` as root.

### Controller authentication

Check [issuer pins and approvals](src/trust/README.md) with `cargo test --locked --bin xax -- trust:: attestation:: security:: session::approval first_use bonds::`. For a real GIP v1 certificate, set `XAX_TEST_GIP_CERT` to the controller’s DER certificate file and run `cargo test --locked production_accessory_credential -- --ignored`. Keep individual credentials and recordings outside the source tree.

For an unfamiliar issuer, check that [approval](README.md#uncertified-devices) appears after encrypted discovery and before Linux exposes input. Deny the first request, pair again and approve only a trusted device. Reconnecting should need no further approval until unpaired. Deny Chatpad access and check the gamepad still works. Test `xax chatpad SLOT on` and `xax chatpad SLOT off` separately.

### Windows capture tests

Set the variable for the recording to its uncompressed PCAPNG path. Run `cargo test --release --locked FILTER -- --ignored` using the matching filter.

| Recording | Variable | Filter |
| --- | --- | --- |
| Original adapter and Xbox One S (Der-Eddy) | `XAX_TEST_GIP_ONE_S_CAPTURE` | `one_s_v2_capture` |
| Slim adapter and Elite Series 2 (WernerAUT) | `XAX_TEST_GIP_V2_CAPTURE` | `production_v2_attestation_capture` |

## Hardware test specification

Use one wireless adapter and two physical controllers. Label the controllers A and B so you can follow each one across reconnects. The [hardware compatibility matrix](README.md#hardware-compatibility) tracks coverage by model.

### Setup

Start Xax and identify the adapter with `xax probe`. Have `evtest` and a game or tool that can send rumble to a selected controller ready. Use `xax status` to find the current slot and input event number for each controller. After a reconnect, check the mapping again and reopen `evtest` if the event device changed.

### Test cases

Record a pass, failure or skip with a reason for each applicable case. Repeat the controller tests for each radio. Watch `xax status --watch` alongside the [service logs](README.md#main-controls). For a local USB build, use [foreground testing](README.md#foreground-testing).

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Pairing | Cancel `xax pair --wait` with `xax pair --stop`, then pair A and B separately. Move a stick on each. | Cancellation leaves saved devices intact. Each controller has an encrypted slot, distinct event device and input reports. |
| Saved startup | Power on A then B with pairing closed. Reverse the order on a cold start. Repeat with A’s stick moving for the first ten seconds. | Each authenticates on its first association. Input starts only after protected discovery. Starting B never interrupts A. |
| Re-pairing | Record `xax paired`, unpair A by ID and pair again. Repeat by slot and use the adapter button where available. | Only A powers off and disappears. Its ID returns, B keeps working and only the button run logs `Adapter pairing button pressed`. |
| Input and rumble isolation | Open each gamepad in a separate `evtest` terminal. Hold a button on A while moving a stick on B, then release and swap roles. Send rumble to A and B in turn. | Each terminal shows its own controller’s actions, including the button release. Only the selected controller vibrates. |
| Long rumble | Play a continuous gamepad effect and stop it after one second. Repeat with a long finite effect and with an in-place update to zero strength. Try both a receiver and a shared station. | Sustained vibration continues through renewals. No stale commands restart the motors after a stop. Check missed stops separately from intentional diagnostic pulses. |
| Desktop tray | With A and B connected, disable **Controller rumble** on A. Toggle **Global rumble** off and back on, then test both pads. Select **Turn off controller** on A, wake A and check its settings. | Only B can vibrate. The badge goes from 2 to 1 and back to 2. B keeps working. A reconnects without pairing and still has rumble disabled. |
| Input latency under load | Run `xax status 1 --watch` and `xax status 2 --watch`. Move both sticks continuously until each slot shows 256 driver delay samples. Tap buttons rapidly on both pads and repeat with rumble active. | Both slots keep reporting and each press and release reaches the correct event device. Record p50, p95 and maximum driver delay for each slot with and without rumble. Compare repeated runs on the same hardware and workload. Exclude idle gaps from the comparison. |
| Reconnect during play | Turn A off during rumble while continuing to play on B. Wake A and repeat with the roles reversed. | The other player keeps control throughout. The returning controller works without pairing again. Two gamepads remain active, with no stuck input or rumble. |
| Interrupted reconnect | Keep playing on B. Wake A, briefly interrupt its power during identification or authentication, then wake it again. Watch `xax status --watch` and the service log. | A completes encrypted discovery and delivers fresh input without pairing again. B keeps its event device and continues reporting input. The adapter does not reset. |
| Battery and triggers | Check both batteries after reconnect and run the [trigger test](README.md#foreground-testing) on each supported controller. | Battery levels belong to the right devices. Each trigger pulses in order with the grips quiet. |
| Connection history | Play 50 seconds, then inspect `xax status 1 --json`. Reconnect A in a different slot while B keeps playing. | A’s last eight windows follow it. Its disconnect shows the reason, reconnect count and input gap. No window spans the outage. B’s history stays independent. |

If setup stalls, record the last successful step, byte counts, reason for failure, next association and first encrypted input from `journalctl -b -t xax -o short-precise`. Measure retry delay separately from the successful exchange. A timeout should affect only the controller being set up.

### Multiplayer session

For this run, start with A paired and B unpaired. Start a local game with A, pair B during play and finish a full two-player session. Check that each player keeps control of their character through the reconnect case above. Record the game, session length and any player reassignment. Repeat on the slim adapter. For four- and eight-controller runs, record the actual player count and check input and rumble for each player.

### USB receivers

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Isolation | Leave the card service off. Record Wi-Fi carrier changes and radio blocks. Plug and unplug the receiver, including a software-blocked one if available. | Computer Wi-Fi stays connected with unchanged counters and blocks. The blocked receiver stays blocked. |
| Binding | Install, replug and check `xax probe` and `xax status`. Clear a receiver software block using only the command printed for that switch. | The service starts on the correct transport once the driver binds and the block clears. |
| Warm reboot | Leave the receiver powered through two host reboots. On each boot check `xax probe`, the kernel log and the receiver service log. Turn on A normally. | The receiver binds and A delivers encrypted input without a replug or pairing. A stale ROM patch lock triggers one new probe on the same USB device. Healthy boots skip recovery. |
| Original and slim adapter lights | Connect A, press the dongle button and run `xax pair --stop`. Connect B. Turn off A, then B. | The light goes solid, blinks while pairing is open, returns to solid on cancellation and goes out only after both controllers leave. |
| Integrated receiver | Check `xax probe`, the kernel log and `/sys/bus/usb/drivers/mt76x2u/new_id` before and after starting the receiver. Pair with `xax pair --wait`. | A verified receiver binds to its own radio. Xax leaves no new USB match behind. Encrypted input works without external button or LED transfers. |
| Saved channel | Move the dongle to another port. Turn A on ten seconds after startup. Repeat with A off. | The last working channel gets 15 seconds if permitted. An empty scan returns there after a minute. Only encrypted input updates the preference. |
| Channel recovery | On a multichannel receiver or dedicated card, take A out of range twice on one channel within two minutes. Repeat with B still playing. | After losing the last player, Xax tries an eligible alternative with pairing closed. B prevents a change. `xax status SLOT` records the reason. |

### Physical warm restart

Pair one controller with this version of Xax under the test account. Stop the driver, leave the adapter plugged in and wake the controller. The test needs exclusive USB access and access to `/dev/uinput`. Replace `PORT` with the port from `xax probe`.

```sh
XAX_TEST_PORT=PORT cargo test --release --locked --test warm_restart -- --ignored --nocapture
```

Move a stick during each of the five restart cycles. Each cycle passes when the stock wireless session starts, encrypted input returns and the adapter keeps its USB device number. To exercise a direct USB installation, set `XAX_TEST_FIRMWARE` to a verified local image. That test additionally requires a firmware warm reset and rejects cold uploads.

### Accessories and audio

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Idle playback and recording | Play quiet audio beyond the normal shutoff interval without touching controls. Repeat with microphone capture alone. Stop both for ten seconds and resume each separately. | The controller stays awake during use. Wireless counters pause at idle and resume without a replug. With both streams idle, normal shutoff works. |
| Per-controller sleep setting | While playing audio, run `xax keep-awake 1 off`. Check `xax paired`, reconnect the controller in a different slot, and check its tray menu. Turn the setting back on there. | Audio continues after switching the setting. Only the selected controller can now sleep during playback. The saved setting follows that controller and the tray reflects the change. |
| Headset mute | Play quiet audio while watching the microphone input meter. Check **Mute speakers**, then **Mute microphone**. Clear each in the same order. | Each checked stream goes silent independently. The other stream continues. Unmuting restores live audio at the previous volume without replaying buffered speech or interrupting the connection. |
| Two controllers | Play stereo through a Series controller while moving the Xbox One stick. Repeat with sustained rumble, rapid refreshes and stops. | Both deliver input. Record skipped periods, negative acknowledgments and report gaps. Check vibration and audible quality separately. |

### Accessory hotplug during direct replies

Use two saved gamepads on a [direct-capable Wi-Fi card](WIFI.md#direct-empty-replies). Start with accessories detached and run the [cold timing comparison](WIFI.md#comparing-recovery-without-controller-presets) with presets and stored offsets disabled. Circle both sticks until both slots confirm direct replies. Check `xax wifi export-timing INTERFACE` before, during and after each attachment.

1. Attach one accessory at a time. Check that the other gamepad continues to deliver reports. For a Chatpad, check key delivery and revocation. Check that typing or microphone packets alone cannot confirm direct timing.
2. For mono or stereo playback, check that only the affected slot reserves command delivery and stops advertising a direct profile. Check `xax status SLOT` for submitted and dropped periods. Test mute and volume with the headset off your ears. Read back supported values with `xax control ADDRESS mixer`.
3. Disconnect the accessory and move both sticks again. Check both slots for fresh input and renewed confirmation. Check for retries, reconnects and long report gaps in each movement period. Confirm that the cold comparison left the saved offsets unchanged. Repeat after a rest and on a connected Wi-Fi network before drawing conclusions about shared airtime.

## Wi-Fi card tests

**Keep independent access to the machine.** Sharing can leave Wi-Fi stalled after a test. Use [current udev rules](packaging/80-xax.rules), substitute the station name for `INTERFACE` and record the [radio capabilities](WIFI.md#build-and-check-the-radio) before starting. Check Wi-Fi through that interface, even if Ethernet works.

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Service and tray | With no dongle, enable `sudo xax wifi on INTERFACE`. Check `xax wifi status`, `xax probe` and `xax status --json`. Cancel a mode change in the tray, then switch modes. | Commands select the enabled card. Cancellation changes nothing. The selected mode persists across `sudo xax wifi off` and re-enabling. |
| Card hotplug | Enable a USB Wi-Fi card, boot without it, insert and reinsert it, then disable it while absent. | The same card starts on arrival and delivers input. Reinsertion after disabling leaves it off. |
| Shared profile | With one populated receiver profile, change a nickname from the card and reconnect the receiver. Try multiple populated profiles on a test system. | The nickname follows the controller. Multiple profiles produce an error without merging or overwriting them. |
| Dongle priority | With two saved controllers on Wi-Fi, plug in two receivers and remove one at a time. Repeat a quick replug. Check service logs and failed units. | Wi-Fi yields until the last receiver leaves. USB units stop cleanly. The card resumes encrypted input without another pairing. |
| Persistent gamepads | With supplemental Wi-Fi enabled, open each of two gamepads in a separate `evtest` terminal. Hold a button and move a stick while unplugging the receiver. Reconnect both controllers in reverse order within 30 seconds. Repeat when plugging the receiver back in. | Both readers stay open. Controls return to neutral during the switch. Each controller resumes on its original reader after authentication. No old rumble plays. |
| Reconnect deadline | Turn off A, wait 20 seconds, then switch radios while B keeps playing. Leave A off for another 11 seconds. | A’s original reader closes about 30 seconds after A went offline. B keeps its device. Turning A on again creates a new gamepad. |
| Explicit override | Use a distinct computer-card profile with `--wifi-only`, then plug and unplug a dongle. | The computer card stays selected. A second session cannot advertise the same identity. |
| Dedicated mode | With a disconnected card and NetworkManager and `nmcli` 1.58+, test a dongle handoff, normal stop and interrupted exit. Repeat on an unmanaged card. | The service pauses eligible scans and auto-connect. Cleanup restores management and any station it brought down. A replacement interface stays untouched. |
| Fixed channel | Compare manual connected sharing with dedicated `--channel N` during pairing, idle scanning and repeated link losses. | Each stays on its selected channel and leaves the automatic dedicated preference unchanged. |

### Fresh pairing without a dongle

Use a controller that has never paired with this **receiver address**. Even after `xax unpair`, the controller can remember it. Keep other controllers off. Pairing may replace its previous association. Leave existing Xax records intact.

1. Build with `cargo build --release --locked`. Unplug Xbox receivers, [stop an active card service](WIFI.md#foreground-sessions) and check `./target/release/xax wifi probe INTERFACE`.
2. Choose the command for your saved profiles. Stop if multiple profiles contain controllers.
   - **No populated profile.** Run `sudo ./target/release/xax wifi run INTERFACE --share --pair`. For a dedicated test on a disconnected card, replace `--share` with `--channel 36` or another permitted channel.
   - **One populated profile.** Run `sudo ./target/release/xax wifi run INTERFACE --auto --share` or use `--auto --dedicated` on a disconnected card. In another terminal run `./target/release/xax pair --wait --port wifi:INTERFACE`. Successful pairing updates the existing profile, even if it belongs to an unplugged receiver.
3. Turn on the controller, hold sync until rapid flashing and follow the [pairing prompts](WIFI.md#pair-and-check-input). Record the channel, reply route, acknowledgments, failures and time to association. Move a stick and require encrypted reports in `./target/release/xax status --port wifi:INTERFACE --watch` and input in `evtest`.
4. Stop with Ctrl-C, repeat the run command without `--pair` and turn on the controller normally. Require fresh encrypted input with pairing closed. Score pairing and reconnect separately.
5. Stop with Ctrl-C. Restore the original network and restart any previously active service.

### Check a running shared session

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Disconnected to connected | Start Shared on a disconnected station. Move both sticks while allowing auto-connect. Try the same and a different channel, a failed activation and a disconnect. | Wi-Fi activation has priority. On compatible radios both Xbox interfaces and associations survive. Otherwise Xax releases the radio, neutralizes input and keeps active gamepads up to 60 seconds. Pairing stays closed. |
| 2.4 and 6 GHz | Test a dual-band network, a locked profile and a missing 5 GHz candidate. Run the [band change checks](WIFI.md#internet-on-the-same-radio) for at least six minutes with two controllers. | Compatible 2.4 GHz can stay as fallback. A move from 6 GHz holds the selected 5 GHz AP and restores the original AP and power setting on normal exit when possible. Locks and manual changes are respected. |
| Separate channel | Start automatic sharing with a saved controller and a compatible station. Check both channels with `iw dev`. Repeat on a busy station. | At most one passive survey starts before setup. A busy refusal permits one retry. Failure leaves a legal shared fallback. No further survey during play. |
| Passive quality | Move A’s stick for 20 seconds, then B’s for 20 seconds. Rest both for 20 seconds and repeat with audio. | Check [wake gaps and scored windows](WIFI.md#passive-optimization-in-shared-mode) per player. Normal rest stays neutral. A read-only session leaves history files untouched. |
| Network load | Check the [Wi-Fi route](WIFI.md#checking-the-link) before, during and after sustained input and downloads. | Record gateway loss and throughput separately from controller gaps. Confirmed stalls release resources, skip the return roam and stop the service with status 69. |

Compare actual station frequencies throughout activation, carrier changes, AP and monitor indices, controller associations and encrypted input gaps. A persistent Linux input device alone cannot prove uninterrupted radio service.

For read-only checks, replace `FILTER` with `linux_wifi_station_selection` for discovery, `linux_wifi_cached_scan` for a recently seen AP, `linux_wifi_activation_priority` for a connected NetworkManager station or `linux_wifi_shared_reception` for nine seconds of counters on a running shared session.

```sh
XAX_TEST_WIFI=INTERFACE cargo test --offline --locked --bin xax -- --ignored FILTER --nocapture
```

Start `iw event -t` before waking a saved controller to check [background scans](WIFI.md#background-scans-during-play). Leave the network picker closed. Compare at least two normal scan intervals with status wake gaps and gateway replies. Check for `Deferred periodic Wi-Fi scans` during setup and `Restored Wi-Fi background scan timing` after cancellation or last disconnect.

### Startup while Wi-Fi is scanning

For a live survey, use an idle, connected 5 GHz station that supports two channel contexts with a Wi-Fi Direct group owner and a monitor. Build the test binary as a regular user with `cargo test --offline --locked --bin xax --no-run`. Use the executable path printed by Cargo in place of `TEST_BINARY` below. The test needs `CAP_NET_ADMIN` to request passive scans. They can briefly interrupt Wi-Fi or controller input. The test does not create a controller network, change the Wi-Fi connection or restart a service.

```sh
sudo env XAX_TEST_SPLIT_WIFI=INTERFACE TEST_BINARY --ignored --exact session::wifi::interface::discovery::tests::linux_wifi_busy_scan --nocapture
```

The test starts a passive scan on the station frequency if another scan is not already running. The first request to survey the alternatives must return `EBUSY`. Expect either reuse of fresh observations or one retry. Compare the output with `iw event -t` and check that the station frequency and carrier change count stay the same.

### Two saved controllers on a separate channel

With Wi-Fi on a supported 5 GHz channel, run `bash tests/wifi-split.sh INTERFACE --probe` as a regular user. This read-only check simulates a restriction on starting 5 GHz networks inside the test process. It checks whether Xax can keep the station connected and choose a permitted 2.4 GHz channel for the Xbox group owner. Linux channel permissions stay unchanged.

To test the radio, start with the Xax Wi-Fi service running and both saved controllers powered on. Run `bash tests/wifi-split.sh INTERFACE --live`. The script uses sudo to stop that service temporarily and restores it on exit. This interrupts controller input, and sharing the radio can disrupt network traffic. Pairing stays closed. The test allows 60 seconds for both controllers to deliver encrypted input and stay connected together for three seconds. It checks the station channel and carrier change count afterward. Logs are saved in `target/wifi-split-*.log`.

### Isolate a shared Wi-Fi receive stall

**This test can leave the selected Wi-Fi card stalled.** Keep independent access to the computer. Turn Xax Wi-Fi off, stop any foreground sessions, unplug Xbox receivers and leave controllers off. Use a NetworkManager Wi-Fi connection with a private IPv4 gateway that answers ping. Run `bash tests/wifi-isolate.sh INTERFACE` as a normal user. Only the hardware check runs with sudo.

Install the current [udev rules](packaging/80-xax.rules) before testing with NetworkManager. The test uses the [normal sharing setup](WIFI.md#internet-on-the-same-radio), including the selected AP role and a temporary move from 6 GHz if needed. It holds each configuration for 140 seconds on the same station, starting with the station alone, then adding the closed Xbox AP alone, the passive monitor alone, and finally both. Each phase releases its temporary interfaces before the next. No controller traffic is generated and the test never opens a pairing window.

The test pings the Wi-Fi gateway through the selected interface every ten seconds. A missed reply triggers two quicker checks. Three consecutive misses stop the test and suppress the return roam. Ctrl-C also ends the test. Save the first failing phase and the last few lines of output. The optional `qN` values show the queued count, head and tail of each driver receive queue when mt76 exposes them. There is no need to enable debugfs. A pass covers these idle configurations only. Assess controller traffic and sustained Wi-Fi use separately.

### Reproduce the pairing timing checks

Run `bash tests/wifi-pair.sh --check` from the checkout for the software checks. For hardware trials, start with the Xax Wi-Fi service running but idle, a saved controller and all pads off. Unplug all receivers except for the USB comparisons below. Run one command at a time as your normal user. The script builds the checkout, uses sudo to stop the affected services, records a local log under `target/wifi-pair-*.log` and restarts the installed services on exit. **Sharing can interrupt Wi-Fi.** Keep independent access available.

**Recovery warning.** `--new-address`, `--observe` and `--prepared` can change the receiver remembered by the controller even if a trial fails. Keep the saved Xax records. After restart, unplug the dongle and try normal power-on. If needed, switch the controller off, run `bash tests/wifi-pair.sh INTERFACE --restore` and sync at `READY`. If the card lacks temporary station support, pair back using the original dongle. Verify a reconnect with pairing closed.

| Command | What to measure |
| --- | --- |
| `bash tests/wifi-pair.sh INTERFACE --share` | Shared channel and empty profile at the usual address. Power the pad on normally at `READY`. At `Prepared a directed reply` or after five seconds, hold sync once. Record the first ACK, association and encrypted input separately. |
| `bash tests/wifi-pair.sh INTERFACE --new-address` | Fresh receiver address, no preloaded station entries, no dongle. Read the recovery warning first. |
| `bash tests/wifi-pair.sh INTERFACE --restore` | Pair the same controller back to the usual address using the card alone. Prepare temporary transmit entries for the saved addresses before opening pairing. |
| `bash tests/wifi-pair.sh INTERFACE 36` | Dedicated channel on a disconnected station. Substitute another permitted channel as needed. |
| `bash tests/wifi-pair.sh INTERFACE --monitor-first` | Shared channel, request 6 Mb/s via the monitor for the first reply if available, then use the AP. Test builds only. |
| `bash tests/wifi-pair.sh INTERFACE --silent` | Advertise pairing but withhold all Xax replies. Watch for the selected pad's association for up to 30 seconds after its first pairing request. No controller is admitted. |

For enrollment trials, wait for `READY`, power on one saved controller and follow the timing prompt. Count a restart prompt as a miss for a one-press test. For a recovery trial, restart immediately and hold sync within the same window. Move a stick. Require encrypted input at the selected address and a matching credential in the temporary profile. Check `xax wifi status` and network cleanup separately.

Use `bash tests/wifi-pair.sh INTERFACE --enroll` **only to add a controller to the real profile**. It runs the automatic foreground driver and opens pairing once. Wait for `Pairing open`, then try the controller. Stop with Ctrl-C after the result. Check a normal power-on with pairing closed as a separate test.

#### Optional USB comparisons

Connect exactly one original or slim Xbox dongle online under `mt76x2u`. Start with both services active and all pads off. The script pauses both services. Leave the receiver connected and its sync button alone. Both radios must permit the same channel. The passive observer checks for a closed Xbox beacon before pairing opens. After the services restart the dongle has priority again.

| Command | What to measure |
| --- | --- |
| `bash tests/wifi-pair.sh INTERFACE --observe` | Repeat the new-address trial with the dongle listening on a passive monitor. |
| `bash tests/wifi-pair.sh INTERFACE --prepared` | Same trial with temporary station entries ready before the first request. This and `--restore` use up to eight known addresses. Neither copies credentials. |
| `bash tests/wifi-pair.sh INTERFACE --reference` | Use the original dongle to pair at its usual address while the computer card listens. The dongle must match the saved profile. |
| `bash tests/wifi-pair.sh INTERFACE --timing` | Leave controllers off. With pairing closed, compare the USB monitor's own address against a reserved address with no receiver. Measure with and without a matching entry. For USB also check an unrelated entry and its removal. Repeat with a conventional AP if available. |
| `bash tests/wifi-pair.sh INTERFACE --qos` | Leave controllers off. With pairing closed, send empty QoS replies and synthetic Identify commands only to the USB monitor. Compare submission and observation times at the requested setup and play rates. |
| `bash tests/wifi-pair.sh INTERFACE --qos-long` | Keep controllers off for a longer run of the same test. Collect up to 100 samples per frame type and rate setting, with median, 95th percentile, 99th percentile and maximum timings. |

Compare submissions with matched first transmissions before interpreting timing. Host measurements include scheduling and USB batching. An observer can miss frames. A nearby ACK alone cannot prove delivery. Neither QoS trial measures encrypted input latency.

## Sleep and wake

Save your work and keep a physical wake control available. Record `xax probe`, the sleep mode, transport, USB device number and wake policy. **Score wake and reconnect separately.** Check whether the Xbox button woke the host without assistance, then measure time to fresh encrypted input, even after a manual resume.

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Sleep preparation without system suspend | With an active controller, record the channel and run `sudo systemctl start xax-sleep.service`. Check the service log and turn the controller back on. | The controller powers off. Xax releases the sleep lock, restarts on the previous channel if allowed, and delivers fresh encrypted input. This test does not establish system wake. |
| Suspend during pairing | With a saved controller connected, start `xax pair --wait` and suspend while the window is open. Repeat while a new invitation is pending. | The waiter reports cancellation. The receiver advertises a closed beacon and the saved controller can reconnect after resume. The unfinished invitation cannot admit a new controller. |
| Continuous wake | Test each supported original and slim revision separately. Suspend the PC with the adapter plugged in. Wait at least 30 seconds, then turn on a paired controller. Check the USB device number and wake policy before and after. Repeat without unplugging and try a manual resume. | The service reports a wake signal for a paired controller and resumes encrypted input. Manual resume restores input without a wake request. The same USB device returns with its original wake policy. |
| Native wake disabled | Install with `--no-native-wake` and run sleep preparation. | There is no driver detachment, RAM transfer or USB wake policy change. The session returns after resume. |

### Wireless wake listener

The [offline check](#simulated-wi-fi-radios) builds the listener on the host and tests it against [simulated receive events](tests/wake-rx.c) and [USB registers](tests/wake-usb.c). For the following checks use a receiver online with `mt76x2u` and the installed service. Close pairing. Substitute its port and last working channel from `xax status`. Run as a regular user.

- `bash tests/wake-listener.sh --inspect PORT` reads the live AP and beacon without interrupting service. A channel change can invalidate the sample.
- `bash tests/wake-listener.sh PORT CHANNEL` requires all controllers off. It pauses the receiver service and checks the closed beacon. Turn on one saved controller at the prompt. The listener has 30 seconds to recognize the request. Move a stick when the service restarts. Allow 30 seconds for association and 15 more for encrypted input.

The host stays awake. A match verifies recognition of the reconnect request. A timeout is inconclusive. For the NDS32 build, RAM upload, USB port and one-cycle system suspend tests, see [wake firmware development](firmware/wake/README.md).

### Test controller wake on a computer card

Use the current installed build, including its `xax-sleep.service` and udev rules. The hook must wait for the computer-card lock. A binary from a checkout paired with an older installed sleep hook can miss the preparation window. Start with one saved Xax profile and one controller that already delivers input on the card. Save work and keep a physical wake button and independent network connection available. The test never suspends the machine itself.

1. Unplug Xbox receivers. Note the current `xax wifi status`, network and wake settings. Run `xax wifi probe INTERFACE --dedicated` and record the driver, channel choices, WoWLAN and hardware wake state. If the service is active, stop its instance temporarily with `sudo systemctl stop "$(systemd-escape --template=xax-wifi@.service INTERFACE)"`. Leave the card disconnected for the dedicated test.
2. Run `sudo xax wifi test-wake INTERFACE --dedicated`. Use `--channel N` to repeat a specific permitted channel. Add `--pause-nm` to pause scans on a disconnected NetworkManager-managed station with version 1.58 or later. The test selects the automatic profile read-only and leaves pairing closed.
3. Within 90 seconds, turn on the controller and move a stick. After Xax confirms encrypted input, suspend manually within 90 seconds. Confirm the controller switches off. If it stays on or the machine wakes immediately, record that separately.
4. After at least five seconds asleep, turn on the same controller. If the PC stays asleep for 15 seconds, wake it manually. Move a stick after resume. Xax waits up to 45 seconds for fresh encrypted input from that controller on the retained AP.
5. Record the selected sleep mode, approximate time asleep, device wake event counts, IRQ comparison, AP status, whether manual wake was needed and whether encrypted input returned. Compare the probe with step 1. Restore the original network and restart the previously active service with `sudo systemctl start "$(systemd-escape --template=xax-wifi@.service INTERFACE)"`.

A zero exit status means Xax observed one successful suspend, restored its policy and saw the same controller deliver fresh input. Manual resume can produce all three. An upstream bridge IRQ may represent many devices. A missing IRQ or wake counter is inconclusive. Report a controller wake only if the PC remained asleep until the button press and woke without another action. Repeat with the controller left off as a negative control, then wake manually and turn on the controller. An independent receiver is needed to check over-the-air beacon continuity.

For shared testing, keep Wi-Fi connected and use `--share` on both the probe and test commands in place of dedicated options. Skip this if the probe selects P2P-GO, a temporary roam or an unavailable wake path. Check station connectivity and power saving after resume. Repeat a successful trial with `sudo xax wifi run INTERFACE --auto --share --wake` to exercise normal rediscovery and gamepad handoff.

### Computer Wi-Fi wake experiments

Run as a regular user, with Xbox receivers unplugged, pairing closed and controllers off. The scripts build locally and use sudo for the selected test.

With Xax Wi-Fi running, use `bash tests/wake-listener.sh --wifi-observe INTERFACE` and turn on one saved controller at the prompt. A second socket listens for directed requests to this Xbox AP for up to 30 seconds. Xax handles the connection normally and simulates the USB wake decision.

**Manual suspend tests on a dedicated MT7922.** Save work, keep a physical wake control handy and use an independent network connection. Wi-Fi may stall. Stop Xax Wi-Fi and disconnect only the selected station first. These tests require an idle NetworkManager-managed card with WoWLAN and PCI wake disabled. Choose one test per sleep cycle.

```sh
bash tests/wake-listener.sh --wifi-sleep INTERFACE
bash tests/wake-listener.sh --wifi-pattern INTERFACE
```

Both tests create a closed Xbox AP and temporarily pause management of the idle station. The first uses magic-packet wake as a control. The second checks for a firmware-specific exception to the normal Ethernet pattern format. While still awake, turn on one saved controller at the prompt. When its association matches, turn it off. The test programs a pattern for that request's subtype, receiver address, controller address and BSSID. It ignores the retry flags and duration.

At the suspend prompt, manually suspend within 90 seconds. After five seconds asleep, power on the same controller. If the PC stays asleep for 15 seconds, wake it manually. If the light went out, turn the controller back on immediately. The listener never answers requests. It checks the AP and listens on a new socket after resume. Report whether manual wake was required, even if the test passes.

The tests restore the temporary wake settings on exit and release the station. Reconnect Wi-Fi and restart Xax Wi-Fi if previously running. A match after resume only confirms reception while awake. Neither the wake counters nor an unchanged AP interface prove continuous beacon transmission during sleep.

## Recording a result

Include the Xax version or commit, distribution, kernel, adapter and controller models, firmware versions and number of players. For a card, add driver, mode, station and Xbox channels. Distinguish first pairing from reconnects. Give the steps, expected and actual behavior, frequency of failure and any skipped checks.

For a receiver or card problem, review and zip the `xax-diagnostic-*.jsonl` [report](#guided-wi-fi-diagnostics) for the [bug report](.github/ISSUE_TEMPLATE/bug_report.yml), even after failure. It includes hardware IDs, versions, radio capabilities, channels, timings and results. Network and interface names, addresses, controller identifiers, credentials and raw traffic are excluded. You can also [export timing profiles](WIFI.md#sharing-timing-profiles).

Keep firmware, private profiles, credentials, raw journals, terminal transcripts and unfiltered packet dumps out of public issues. Only share an optional [header capture](#wireless-capture) after reviewing it.
