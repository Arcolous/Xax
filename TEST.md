# Testing Xax

## Guided Wi-Fi diagnostics

Choose **Diagnostics → Run diagnostics…** in the Xax tray. The terminal starts as your desktop user, saves a report in your home folder and waits for Enter at the end. **Diagnostics → Save read-only report…** skips the sudo prompt and all active tests. Wi-Fi mode can stay off.

To save the file in the current folder, run `xax wifi diagnose` in a terminal as your normal user. From a local build, use `./target/release/xax wifi diagnose`. Choose the target by number, supply a computer interface name or use `--port PORT` with the USB port shown by `xax probe`. Xax asks before using sudo. Without a terminal it collects a read-only report. You can also request that explicitly with `--report-only`. Use `--output FILE` to choose a new file. Existing files are never overwritten.

1. Leave the selected Xbox receiver plugged in. For an active computer card test, unplug Xbox receivers. Leave controllers off until prompted. Finish any current game or pairing attempt. **Keep independent access to the machine.** Shared testing can interrupt Wi-Fi even after exit. Xax can temporarily move the station to 5 GHz. A disconnected card runs in dedicated mode and automatic connections may pause temporarily.
2. **On a fresh installation choose 2 to pair your first controller.** You can start with an empty profile, without a dongle or earlier pairing. If a controller is already saved, choose **1** to test it. Choose **3** for radio setup alone. Pairing may replace the controller’s previous association. Use a controller that has never paired with this receiver when testing first pairing. An empty profile alone cannot establish this.
3. Follow the **`>>>` prompts**. Xax repeats pending instructions every 15 seconds during long waits. When pairing, power on normally and hold sync until rapid flashing. Follow a restart prompt immediately. If the terminal asks for sync again, hold sync on the same controller until the light flashes rapidly. Keep the sticks still during authentication. If prompted for the first encrypted report, move a stick. Once connected, keep circling the sticks until prompted to stop (at least 12 seconds). Release all controls and wait for the next prompt (at least 12 seconds). Move again for at least four seconds, then release. If enabled, the left grip, right grip, left trigger and right trigger should pulse in order. The reconnect test starts a fresh session with pairing closed. Turn the same controller back on if needed and repeat the exercise.
4. Answer the feedback questions if asked. Attach the `xax-diagnostic-*.jsonl` report to your issue, including when the test failed. The command prints its location. Ctrl-C stops active tests and allows cleanup. The file is local and private to the invoking user. It contains hardware IDs and versions, radio capabilities, channel information, timings and results. It excludes names of networks and interfaces, addresses, controller identifiers, credentials, raw packets and system logs. Review the files before sharing. Terminal messages can contain private details.

Computer card reports include available [confirmed reply timings](WIFI.md#sharing-timing-profiles) in `fixture.report.timing_profiles`. To share only the card details and timings, use `xax wifi export-timing INTERFACE --output timings.json` during play. Add `sudo` to include system profiles even after the controller disconnects.

A receiver report identifies the USB model and driver, whether the station is blocked or missing, and any available Xax channel, connection and USB error counts. Active receiver trials require a working `mt76x2u` station. They use the receiver’s own profile and normal pairing and delivery settings. With capture enabled, controller trials compare channels 1 and 36 when permitted, even after a successful first connection. An explicit channel takes priority. If the preferred comparison channel is unavailable, the suite uses another permitted channel on the opposite band when possible. A successful connection gets a reconnect trial. An associated saved controller that fails setup can get one retry. A saved credential is reused. Cancellation, unsafe station changes, unresolved approvals and terminal failures stop the comparison. The suite never rebinds a driver or uploads firmware. See [interpreting a receiver failure](WIFI.md#diagnose-a-receiver-connection).

Diagnostics asks the selected Xax Wi-Fi or receiver service to stop itself only when idle. The card service can also yield while waiting for a usable channel. Stop a foreground `xax run` first. Older services without diagnostic handoff must be stopped manually or updated. Diagnostics checks the process ID and waits for the service to finish restoring the network before it starts a test. A busy service or a missing acknowledgment prevents the handoff. Xax attempts to restore the original service and station settings after testing. A reception stall or failed cleanup prevents automatic service restart. Check Wi-Fi before starting the service again. The test never unpairs controllers, clears radio blocks, or changes saved network profiles. Only the pairing option adds a controller to the selected Xax profile.

### Wireless capture

For a guided test, run **`xax wifi diagnose --capture`** or press **c** in the test menu to toggle capture before choosing a test. Examples use a receiver on port `1-2` and a computer card named `wlan0`. Substitute your own port or interface.

```sh
xax wifi diagnose --port 1-2 --capture
xax wifi diagnose --port 1-2 --channel 1 --capture
xax wifi diagnose wlan0 --capture
```

Use the second command for the slim adapter report or follow the [Elite Series 1 timing test](#slim-receiver-timing-test) to compare both settings. With `--port`, `--channel` selects the first receiver trial without changing the saved channel preference. It cannot retune a running direct USB session, a computer card or an independent observer.

For a baseline with the original receiver (`045e:02e6`), run `./target/release/xax wifi diagnose --capture`, select the original receiver and choose **1** for a controller already saved on it. Confirm local capture if you have no spare card. Verify the first encrypted input and reconnect results on each tested band. Review the report with `./target/release/xax wifi replay FILE --verbose`. When comparing a slim receiver, note the channel, controller firmware, encryption reply status, first protected response and monitoring drops for both runs.

A reference run with an original receiver (`045e:02e6`, `mt76x2u`) and a `045e:02d1` controller on channel 36 saw a positive local TX copy with four extra zero bytes in both trials. The saved connection rejected a frame with a zero CCMP packet number at 16 ms, received fresh protected data at 524 ms and delivered input at 1,081 ms. Reconnect delivered input in 57 ms with no rejection. Use these as examples of recovery. Timings vary, and the slim report used a different controller and band.

On that original receiver, Linux Wi-Fi reached encrypted input on channels 1, 36 and 165. Direct USB reached input after cold uploads on channels 1 and 165. The independent observer captured 18,889 headers on channel 1 including the controller exchange. On channel 165 it captured only 495 beacons while Direct USB delivered 2,562 input reports. This is why the report tracks session progress and observer coverage separately.

Two Direct USB takeovers from `mt76x2u` on this original receiver saw no association or matching headers. A temporary instrumented build measured a running radio clock and zero transmitted beacons after takeover. Waiting longer for reset completion did not help. A separate USB bus reset triggered a stalled kernel probe until unplug. These observations apply to this original receiver. A takeover from `xone-dongle` using an already resident Xbox image follows a different startup path.

The local monitor records the frames and TX status copies that Linux makes available. Some drivers omit outgoing frames. A local copy cannot prove that the controller received the frame. A radio-only test with pairing closed can produce an empty capture.

**For a guided test, the same command can use two radios.** Xax offers compatible independent cards with idle ones first. If none is available, or if you skip this option, Xax warns that local evidence cannot establish what was transmitted. Enter **y** to continue locally. Enter alone stops before the active test. If an observer cannot start or follow the next channel, Xax attempts cleanup before offering local testing. A setup failure on the main radio still stops that test.

For an independent view of a **separately running** session, leave the target running with this version of Xax. Use a separate computer Wi-Fi card with monitor support. Prefer a disconnected card. From a second terminal, run one of these commands and check the interface name before confirming.

```sh
xax wifi diagnose --port 1-2 --observer wlan1
xax wifi diagnose wlan0 --observer wlan1
```

**Optional Direct USB comparison.** Skip this if you don’t already have the matching firmware. Start your normal Direct USB session with your own file, for example `sudo xax run --usb-firmware /path/to/02fe.bin` for the slim receiver. Use the same Xax build in both terminals. Have `xax wifi diagnose --port 1-2 --capture` ready in a second terminal and start it as soon as Direct USB starts, without `--channel`. Turn on the same controller when prompted. The startup scan lasts up to 60 seconds. A later capture may see only the channel where the receiver settled. New reports include the startup method and, for an idle receiver with pairing closed, the scan time remaining. Diagnostics never searches for, downloads, installs or uploads an image. A running Direct USB receiver has no local Linux monitor. Without an independent card you can accept session-only reporting, which still records timed setup milestones, channel changes, input counts and USB error counters. No capture file is needed for that comparison.

For wireless capture, Xax lists available observer cards and indicates which are connected. The observer must be separate from the target, free of other active interfaces on its radio and available to Xax. It never sends controller traffic or asks the target to pair.

- **Disconnected card.** Confirm with `y`. Xax may pause automatic connections and bring down the idle station temporarily, for up to ten minutes during a guided test.
- **Connected card.** Use a local terminal or keep a second connection available. **Wi-Fi will disconnect. SSH, VPN and internet access can drop.** Only type `takeover` if you want to disconnect the named card. Enter or `y` declines the takeover. Xax starts restoration after at most 60 seconds of takeover, even if a guided trial is still running. Reconnecting can take additional time. This requires NetworkManager and nmcli 1.58 or later, plus a profile Xax can identify and reactivate. Xax keeps the original profile ID in memory and never writes it to the diagnostic files.

When the observer reaches its time limit, Xax keeps the headers already captured and starts restoring the card. A guided trial can continue with local capture. Missing frames after that point tell us nothing about delivery.

In a separately running session, reproduce the problem during the 60-second observation window. The observer follows the selected session’s channel and may miss traffic while retuning. Press Ctrl-C to finish early. Cleanup removes the monitor, restores station and management settings and attempts to reconnect the original profile on the same card, including after a capture error. Xax leaves a replacement interface or a different active connection alone. If restoration fails, reconnect manually and check any VPN or remote sessions. A forced kill or loss of power can prevent cleanup.

For single-radio capture Xax appends `.pcap` to the report path. A simultaneous capture uses a [PCAPNG](https://www.ietf.org/archive/id/draft-ietf-opsawg-pcapng-05.html) file ending in `.pcapng` with fixed interface names `local` and `observer` and a common relative clock. Both files are created with owner-only permissions and refuse to overwrite existing files. Default names use a random suffix. If you set `--output`, choose a filename you are comfortable sharing. Open it in Wireshark. The capture uses relative timestamps from the report start, frame lengths, selected radiotap fields and truncated 802.11 headers. The AP and controllers use fixed replacement addresses. All controllers share one alias, so use one controller. Signal levels, channel numbers, packet lengths, retry flags, power-save flags and timings can reveal when the controller was active. The capture can retain legacy rates and [HT MCS, bandwidth and guard interval](https://radiotap.org/fields/MCS.html) when reported, along with selected ACK, RTS and CTS headers. Bodies, credentials, input reports, hardware addresses and unrelated networks are excluded. Capture stops saving at 8 MiB. The JSONL report records the capture source, channel, frame totals, protected TX status counts, omissions, socket drops when available and any size limit. Timestamps use the kernel receive time when available and the reader’s time otherwise. Neither `--report-only` nor a noninteractive run captures packets.

During active capture Xax checks power state and, when readable, [kernel messages](https://docs.kernel.org/admin-guide/abi-testing.html). Only fixed categories for the selected device, counts and relative timing appear in the report. For USB, a bounded check for earlier probe errors requires a matching port and current enumeration in the kernel ring. Missing history, unavailable kernel access and an empty capture cannot rule out a driver issue. Never attach a firmware image, raw journal, terminal transcript or an unfiltered packet dump.

#### Slim receiver timing test

A v0.6.0 report (`a964d1f`, Elite firmware 2.3.2388.0) on channel 1 reached the encryption reply on Linux Wi-Fi. The old message `enabled wireless encryption` recorded local submission. The log did not show a protected metadata response on those attempts. Direct USB verified 286 metadata bytes and delivered input on both cold start and takeover. The report also included earlier Active and security timeouts. Check those separately from failures after the encryption reply.

Use the same build, slim receiver (`045e:02fe`) and Elite Series 1 (`045e:02e3`) for both runs. Both settings include the retry fix. Only the second enables the delay. To isolate the retry fix itself, also collect a run with the earlier build if available. Set the variable after `sudo` so it reaches the process running the trial.

```sh
sudo env XAX_WIFI_DEFER_ELITE=0 ./target/release/xax wifi diagnose --port 1-2 --channel 1 --capture
sudo env XAX_WIFI_DEFER_ELITE=1 ./target/release/xax wifi diagnose --port 1-2 --channel 1 --capture
```

Choose **1** for a saved controller or **2** to pair. Compare first connections separately from reconnects on the same channel. Repeat in reverse order with the same starting power state. In `wifi replay FILE --verbose`, check for the deferred poll, a negative TX report, any retry, the first fresh protected frame, verified metadata and sustained input. Keep both reports and their captures.

The trial skips the first eligible poll processed after Xax submits the encryption reply, even if the poll arrived late. With regular polls about 8 ms apart and no other traffic, Pause moves to poll two and Identify to poll three. Check that a third window opens. Fresh protected data can open a window immediately. Only an independent capture can show how far apart the radio sent the frames.

`protected_setup.deferred_poll` appears only when Xax actually skipped a poll. A capture-wide negative TX count may refer to another command. For the encryption reply, check `protected_setup.padded_failure` and the `negative_ack_retry` submission separately. The same option works with foreground `xax run`. It has no effect on other controllers, receivers, computer Wi-Fi cards or Direct USB.

### When the first controller will not pair

Choose **2** even if previous pairing attempts have all failed. Wait for the prompt before pressing sync. If Xax tries another setting, repeat the requested steps with the same pad. When an approval prompt appears, use the normal desktop notification or the approval command shown in the terminal. Only approve a device you recognize.

To test an unpaired second controller, leave the first controller saved and switched off. Start with both controllers off. Choose **2**, then turn on only the second controller when prompted. Look for **This controller had no saved entry before sync** in the result. A controller removed from Xax may still remember the receiver address.

The log records whether the profile started empty and whether the controller that sent the sync request was already saved. An existing pairing alone cannot change a failed pairing trial into a saved-controller test. Xax keeps testing pairing until the credential is accepted or comparisons end. Each pairing trial reports the first stage that did not complete. It distinguishes no discovery traffic, discovery without a sync request, a failed reply submission, an unknown delivery result, a negative TX report, and a positive acknowledgment without association. Later checks cover polls and Hello, identification, authentication, saving, approval, encryption and usable input. If the pairing was saved before a later failure, the suite can continue with a saved-controller test. A first-use failure is useful evidence even when no controller ever connects. Submit the report even if pairing never completes.

### What the suite compares

For ordinary pairing, saved-controller and reconnect trials, the controller must deliver changing input, stay connected at rest and deliver fresh movement and a final release on the same connection. A gap of two seconds or more between observed changes restarts the movement interval. A controller can stay silent after releasing the controls if the wireless link stays up. Each phase has a 20-second deadline. Missing movement or release makes the result inconclusive. A disconnect during the exercise fails the trial. The exercise records milestones without recording stick positions or button values. Timing calibration uses its own measured movement windows.

When replaying older reports, check first input separately. A trial that recorded first input alone cannot establish sustained movement or recovery from idle.

The suite uses the driver’s channel, role, authentication and input paths. A shared preflight checks the station alone, the AP or group owner alone, the monitor alone, and both temporary interfaces together when a private Wi-Fi gateway answers. It stops after three unanswered probes. These short checks can miss delayed failures. For a longer test see [receive stall isolation](#isolate-a-shared-wi-fi-receive-stall).

On generic cards in shared or dedicated mode, each comparison keeps the settings that got the controller furthest through setup. For example, if only a group owner reached Hello, Xax can test another rate on that group owner. It skips duplicate configurations. After a definite radio or association refusal, the suite excludes that shared role. On a dedicated card it excludes only the failed combination of role, channel and station state. Silence, uncertain transmission, failed authentication or a changed station stop comparisons.

| Evidence | Possible comparison |
| --- | --- |
| Radio setup failed | Another eligible shared role, or another permitted band on a dedicated card |
| Association without Hello | An idle, unmanaged dedicated station temporarily down |
| No sync request | Stop on a generic card. A device-specific diagnostic can still try another permitted band or eligible shared role |
| Two missed pairing replies with no station prepared at sync | Try preparing a temporary station at the next sync on a capable generic card |
| Generic card receiving sustained polls without Hello | Try the alternate host rate policy or switch from driver queues to host replies. Compare U-APSD where supported |
| Intel `8086:43f0` tried to create a temporary station at sync and the pairing replies failed to establish the link | Skip setup at sync while retaining the previous power-on and recovery paths |
| Pairing request without association, or two missed replies followed by a stall before Hello on Intel `8086:43f0` | Monitor first, AP only, monitor retry without temporary station preparation, or another eligible role or band |
| Setup stalled before key installation | Host delivery with fixed or driver-selected rates, then driver-managed U-APSD where supported |
| Lost input or wake gaps of at least 250 ms during activity | Another permitted dedicated band or an eligible shared role |

Card trials have deadlines and stop after a working configuration or six attempts per test stage. Captured receiver tests use the two-band schedule described above. Reconnection uses a fresh socket and requires newly authenticated input from the same controller. The trial records the chosen configuration, each failure and the checks that could run. Each comparison lists checks that started or stopped passing relative to the first trial for the same goal and the change in time to input when measured. Without a TX report or subsequent controller response, delivery stays unknown. Results describe this session and cannot establish the exact over-the-air behavior or prove a firmware defect.

After cleanup, Xax can offer to remember a generic card’s shared or dedicated settings. The same controller must deliver encrypted input twice, including a fresh reconnect with the same role, channel and delivery settings. In shared mode the Wi-Fi station must receive traffic on both runs. Press Enter to keep the results in the diagnostic file only. Replay and `--report-only` never save settings.

### Calibrate a computer Wi-Fi card

Use a local terminal, unplug Xbox receivers and leave one controller ready. Active tests can interrupt Wi-Fi. Keep another connection available. Replace `wlan0` with the interface to test and choose a new output file.

```sh
xax wifi calibrate wlan0 --output calibration.jsonl
xax wifi replay calibration.jsonl --verbose
```

1. Choose a saved controller or first pairing. Pairing saves the bond even if you decline the final settings prompt. A connected card uses shared mode. A disconnected card uses dedicated mode. MT7922, Intel PCI `8086:43f0` and Xbox receivers are excluded.
2. Move the sticks and tap buttons until the test ends, up to 32 seconds after encrypted input starts. After the initial 12 seconds, Xax tests host empty replies at 62, 30 and 94 ms in four-second windows. It tries the other gameplay rate policy at the best interval. Setup rates stay unchanged. With U-APSD the driver handles empty replies, so only setup and reconnect are tested.
3. Reconnect the same controller when prompted. For a changed timing choice, move the sticks for another four seconds. Press Enter at the settings prompt to leave existing preferences alone. Answer **y** to remember the verified configuration for this controller, card and mode.

Each `pacing` event includes wake p95 and maximum, driver delay, input count and matching empty-reply ACK results. Missing ACK feedback stays unknown. A usable window needs movement, 160 wake intervals, 80 input reports, 16 submitted empty replies, measured driver delay below 10 ms and no wake gap of 250 ms or more. A change must improve p95 by at least 10% or reduce the maximum by at least 8 ms without increasing p95. Xax also checks for worse ACK results, reduced traffic and delayed replies. It repeats the winning trial before reconnecting. Xax skips the save prompt if the new connection has too few reports, worse delivery or wake p95 more than 10% above the repeated result. Inconclusive timing leaves the standard timing in the proposed configuration. These measurements describe controller traffic. Measuring end-to-end button latency requires a separate test.

### Replay a submission

```sh
xax wifi replay FILE
xax wifi replay FILE --verbose
xax wifi replay WIFI_REPORT --compare USB_REPORT
```

Replace `FILE` with the submitted file. The default view separates pairing, saved connection and reconnect results. Add `--verbose` for the timed protocol steps, policy choices, checks and differences between trials. Replay runs without sudo or hardware. It reconstructs the relevant Linux capability fields, runs the current driver and role selectors, and processes timestamped protocol milestones to recompute checks and comparison choices. Compare the recorded settings with the current choices for passing and failing trials. Captures with an interrupted last write can still be read through the last complete line.

Use `--compare` for a Wi-Fi report and a Direct USB report. Replay shows the time from the first encryption reply submission to input and independent coverage on each common channel. It compares outcomes only on channels where both backends recorded that submission. Scanning a channel alone does not count. If the channels differ, repeat the Linux Wi-Fi test with `--channel N --capture` using the channel that delivered Direct USB input, if Linux permits it. Confirm that both tests used the same receiver and controller. The reports contain no unique IDs to verify that automatically.

Each JSON line carries a sequence number, monotonic microseconds from the start, a trial number and a typed event. Inspect `receiver`, `plan`, `kernel`, `resync`, `enrollment`, `request`, `submitted`, `send_error`, `status`, `protected_setup`, `sample`, `transport`, `wireless_capture` and `end` events for the exact settings, numeric kernel errors, ACKs, timing distributions, receive rejections and outcomes.

For a disconnect after encryption, start at `encryption_reply`. Compare `unmatched_tx` with matched `status` events, then follow `setup_tx`, `protected_frame` and `first_rx` through the `protected_setup` summary. An unmatched copy records the result reported by the driver separately from delivery decisions. The `delivery` records match scrubbed headers by direction, frame type, timing and available sequence and traffic IDs. ACK timing and subsequent uplinks are candidates only. Multiple peers, packet drops, omissions or incomplete observation suppress missing-frame findings. `host` events flag coincident driver or power problems. `live` samples hold a restricted view of an already running session. The first rejection reason and sampled frame details are available in the JSONL even without a capture. Older reports lack those details. See [receiver diagnostics](WIFI.md#diagnose-a-receiver-connection).

On Intel `8086:43f0`, `prepare_first_pairing` in the plan means the trial can create a temporary station at sync. Check whether `station_prepared` came before the request or between the request and first submission. A refused attempt records `station_unavailable` and the kernel error number when available. The `submitted` event records the actual route. Compare `first_reply_us` with the delivery reports and time to association.

The `resync` event records the poll count and what triggered recovery (a fresh sync request, sustained polling or link loss). The prompts have separate `restart_requested` and `resync_requested` markers. Look for the next `request`, `submitted` and `status` events. Replay also recognizes `host_fallback` in older files. That event records a switch to host replies during an existing association.

Replay uses sanitized observations. It cannot reconstruct packet bodies, independently authenticate a controller or confirm a patch on the original radio. Add regression coverage for a matching card and a nearby unaffected model, then verify on hardware.

## Hardware test specification

Use one wireless adapter and two physical controllers. Label the controllers A and B so you can follow each one across reconnects. The [hardware compatibility matrix](README.md#hardware-compatibility) tracks coverage by model.

### Setup

Start Xax and identify the adapter with `xax probe`. Have `evtest` and a game or tool that can send rumble to a selected controller ready. Use `xax status` to find the current slot and input event number for each controller. After a reconnect, check the mapping again and reopen `evtest` if the event device changed.

### Test cases

| Case | Procedure | Pass criteria |
| --- | --- | --- |
| Computer Wi-Fi isolation | Leave the optional card service disabled. With Wi-Fi connected and Ethernet available, record the computer interface’s carrier change count. Plug in the dongle, run `xax probe` and unplug it. Include a receiver with a saved software block if available. | The computer’s connection, carrier count and radio block stay unchanged. A blocked receiver stays blocked. The dongle creates temporary interfaces only on its own radio when enabled. |
| USB activation | Install with the original receiver connected to `mt76x2u`, then unplug and reconnect it. Check `xax status` after the driver binds. | The service survives binding and reports the correct transport. A blocked receiver reports its own switch and starts after that switch is enabled. No manual service restart is necessary. |
| Warm reboot | Leave the receiver powered through two host reboots. On each boot check `xax probe`, the kernel log and the receiver service log. Turn on A normally. | The receiver binds and A delivers encrypted input without a replug or pairing. A stale ROM patch lock triggers one new probe on the same USB device. Healthy boots skip recovery. |
| Original and slim adapter lights | Connect A, press the dongle button and run `xax pair --stop`. Connect B. Turn off A, then B. | The light goes solid, blinks while pairing is open, returns to solid on cancellation and goes out only after both controllers leave. |
| Integrated receiver | Check `xax probe`, the kernel log and `/sys/bus/usb/drivers/mt76x2u/new_id` before and after starting the receiver. Pair with `xax pair --wait`. | A verified receiver binds to its own radio. Xax leaves no new USB match behind. Encrypted input works without external button or LED transfers. |
| Saved-controller startup | With pairing closed, turn on A and then B. Repeat in reverse order across cold starts. Record all associations, timeouts, resets and time to first input per slot. | Each controller delivers encrypted input on its first association. Starting the second never interrupts the first. |
| Saved receiver channel | Record the channel after A delivers input. Move the dongle to a different port and check the first channel in the service log. Repeat after an idle scan with no controllers. | Xax starts on the last working channel whenever Linux permits it. Idle scans and incomplete authentication leave the saved channel unchanged. |
| Delayed power-on after installation | With A paired and off, install Xax and watch `xax status --watch`. Turn A on ten seconds after the installer finishes. Compare the channel at startup and first input. Repeat once with A left off. | On a permitted saved channel, the receiver stays put through A’s discovery and delivers encrypted input. With A off, the receiver starts checking other permitted channels after 15 seconds and returns to its preferred channel after one minute. Pairing stays closed. |
| Automatic channel optimization | Test a receiver and a dedicated card with multiple channels. After stable input, take A out of range until the link times out. Reconnect and repeat on the same channel within two minutes. Watch `xax status 1 --watch`. Repeat with B still playing. | With A alone, Xax tries another eligible channel with pairing closed. The last switch shows the reason and the lost connection retains its channel. B’s connection prevents a switch. Only fresh encrypted input updates the saved preference. |
| Startup and pairing | Plug in the adapter. Run `xax pair --wait` and press A’s pairing button. Leave the controls at rest. Repeat for B. | The pairing light blinks during discovery. Both commands succeed with the controls at rest. Each slot shows an encrypted connection, a distinct event device and at least one report in `xax status --json`. |
| Re-pair by command and button | With both gamepads connected, record their IDs with `xax paired`. Unpair A by ID, watch its light and check B’s input. Run `xax pair --wait`, turn A on and hold its pairing button. Repeat using A’s slot to unpair and the dongle button to open pairing. Watch `xax status --watch`. | Only A switches off and disappears from the saved list. B keeps working. Both runs restore A’s ID and deliver encrypted input. If encryption confirmation times out after A is saved, verification continues until A connects or the original deadline expires. Only the button run logs `Adapter pairing button pressed`. |
| Card toggle | With no dongle, run `sudo xax wifi on INTERFACE` while connected to a compatible network. Check `xax wifi status`, `xax probe` and `xax status --json`. Finish with `sudo xax wifi off`. | The service reports shared mode. Both commands select the enabled card. Disabling it leaves no enabled instance. |
| Wi-Fi pairing and controls | On a clean test installation without a dongle, cancel `xax pair --wait` with `xax pair --stop`. Repeat and [pair A, then B](#fresh-pairing-without-a-dongle). Check `xax paired`, `xax identify 1`, rename, rumble settings, `xax test-rumble 1` and `xax test-triggers`. Restart the service, reconnect and unpair by slot and by saved ID. Restart with no devices and pair A again. | Pairing opens only on request. Each command reaches the intended device without a port flag. Preferences survive restart. Removed controllers cannot reconnect without pairing again. The other controller keeps working. |
| Shared profile | With one saved receiver profile, change a nickname from Wi-Fi and reconnect the receiver. Repeat with multiple populated profiles on a test system. | The receiver sees the change. Multiple profiles produce an error without merging or overwriting them. |
| Shared default | Start shared mode with an unblocked, disconnected card and no dongle. Connect a saved controller and check input. Allow a saved network to auto-connect, disconnect again and repeat with a failed activation. | Independent pairing and reconnect scans work while disconnected. With no active controller, Xax releases both Xbox interfaces when activation starts. After connection the Xbox radio uses a permitted shared or separate channel and passive measurement resumes. After disconnection or a failed activation independent play resumes. The station remains managed, auto-connect settings stay unchanged and no new pairing is needed. |
| Shared handoff | Repeat with a controller running during auto-connect, while pairing, during a dongle handoff and at boot with an available saved network. Compare station state, carrier, Xbox channels, device identity and pairing status. | Activation takes priority before carrier. No pairing invitation reopens. A compatible gamepad retains its device through a 35-second Wi-Fi handoff. Ordinary disconnects and dongle switches still expire after 30 seconds. The MT7922 uses P2P-GO throughout both shared phases. A blocked radio and an incompatible connected channel stay untouched. |
| Shared controller continuity | While moving a stick, let the station go idle and auto-connect on the same channel twice. Compare AP and monitor indices, authentication logs, input gaps, device identity and internet reachability. | With two supported channel contexts and a verified matching target, both interfaces survive and encrypted input continues without a fresh association. Passive recording stops offline and restarts after activation. Unknown or unsupported targets release the radio. |
| Dedicated to shared on the Killer AX1650s | Switch to shared with Wi-Fi disconnected. Once both controllers reconnect, move both sticks while joining a dual-band network. Repeat with only 2.4 GHz available. Record the Xbox channel, Wi-Fi frequency, AP and monitor indices and authentication logs. | The mode change restarts the service. The later Wi-Fi activation should preserve both controller associations and interface indices even if Wi-Fi chooses a different permitted channel. After the last controller leaves, the next session should use the station channel. |
| Optional 5 GHz preference | Start sharing on a dual-band network while connected to 2.4 GHz. Repeat with a band, channel or BSSID lock and with no compatible 5 GHz access point. Check the active profile, station frequency and controller input. | A recent compatible 5 GHz access point on the same network is preferred. A locked profile or absent candidate leaves 2.4 GHz available. Xax never edits the saved profile or forces a return to 2.4 GHz. |
| Shared roam recovery | Run `bash tests/wifi-toggle.sh` to simulate a 6 GHz station that completes authentication on channel 6 after a request for 5 GHz. | Xax checks the resulting connection without waiting for another carrier change, requesting another roam, pinning an AP or forcing a new scan. |
| Dedicated card | Select Dedicated in the tray or run `sudo xax wifi mode dedicated`. With NetworkManager and nmcli 1.58+, start automatic mode on a disconnected card. Test a dongle handoff, normal stop and forced service exit. Repeat with an already unmanaged card and an older NetworkManager. | The eligible station is paused before AP creation. An idle, unmanaged station temporarily brought down by Xax is restored before the pause is released. Check that a station already down stays down. A connecting card and a replacement interface are left alone. Restore shared mode after the test. |
| Dedicated channel scan | With a saved controller off, run `sudo xax wifi run INTERFACE --auto --dedicated` on an idle card. Follow `xax status 1 --port wifi:INTERFACE --watch` for a minute. Repeat with A turned on during the scan, then restart and compare the card and dongle. | Empty stops visit permitted channels with pairing closed and return to the starting channel. Encrypted input ends the scan. The card remembers the new channel across restarts. The dongle retains its own preference. |
| Separate channel at startup | Start automatic sharing on a dual-channel station with a saved controller and no shared rating. Repeat with a stable rating and with all alternative channels rated poor more than 30 minutes ago. Verify both channels with `iw dev` and record station carrier changes. | At most one Xax passive scan starts before setup. After a busy rejection, Xax waits for the station scan and rechecks the cache before retrying once if needed. With Wi-Fi on 149 at 80 MHz, Xbox Wireless can use 36–48 or 165 when permitted. A failed scan with no observations, a driver refusal or unsuccessful discovery leaves a working shared fallback. No scan repeats during play. |
| Fixed channels | Repeat the idle scan, pairing and repeated link loss checks in manual connected shared mode and with a manual `--channel N` on a dedicated card. | The channel remains the station’s primary channel or the requested channel respectively. Neither session reports an automatic channel switch or changes the dedicated preference. |
| Passive channel quality | Start a same-channel session with Wi-Fi connected. Follow `xax status 1 --watch` with two controllers. Move one stick for 20 seconds, switch players for 20 seconds, then rest both for 20 seconds. Repeat with headset playback and check the last-controller timeout test. Record both channels and carrier changes. | Ordinary idle windows remain in health history and leave the scored counters unchanged. Check [wake gap thresholds](WIFI.md#passive-optimization-in-shared-mode) and repeated timeouts separately. The optimizer leaves the Xbox radio on the station’s primary channel and requests no scan or roam. A read-only `--saved` run leaves the shared history file untouched. |
| Passive access point choice | With multiple compatible 5 GHz access points, compare a required startup move from 6 GHz with and without history. Repeat with an expired preferred access point. | A better-rated candidate may win within five signal points of the strongest. A weaker, incompatible or stale candidate outside the selection rules cannot cause a new scan or move. The original return procedure is unchanged. |
| Shared band change | Start on 6 GHz and run the [shared checks](WIFI.md#internet-on-the-same-radio) for at least six minutes with two controllers. Record the profile, IP, power saving, access point, carrier changes, gateway loss and input. Repeat after a manual network change, with a BSSID lock and with no suitable 5 GHz candidate. | Probe changes nothing. The session stays on the selected 5 GHz access point through background scans. Normal exit restores the original access point and power setting on the same connection. A user-selected replacement, locked profile or missing candidate remains untouched. Record handoff loss separately from play. |
| Shared connection loss | Simulate carrier loss, a controller timeout followed by delayed station traffic, and a fresh session on a frozen card. Test interrupted cleanup with `bash tests/wifi-toggle.sh`. | Confirmed stalls skip the return roam, release temporary settings and stop with exit code 69. Crash cleanup never requests a roam. The service leaves reconnection to NetworkManager. USB remains independent. |
| Dongle preference | With a single saved profile and a compatible active Wi-Fi connection, run `sudo xax wifi on` in shared mode. Insert two dongles, then remove one at a time. Check `xax status --port wifi:INTERFACE` and finish with `sudo xax wifi off`. | The card releases its temporary interfaces on insertion and resumes only after both leave. A fresh authenticated input report arrives after the switch. |
| Persistent gamepads | With supplemental Wi-Fi enabled, open each of two gamepads in a separate `evtest` terminal. Hold a button and move a stick while unplugging the receiver. Reconnect both controllers in reverse order within 30 seconds. Repeat when plugging the receiver back in. | Both readers stay open. Controls return to neutral during the switch. Each controller resumes on its original reader after authentication. No old rumble plays. |
| Receiver removal and reconnect | Start with two saved controllers on shared Wi-Fi. Plug in one receiver, wait for both to deliver input and unplug it. Repeat with only one controller on, adding the second after the first delivers input. Also try a quick replug during the return to Wi-Fi. Follow `journalctl -b -u 'xax@*.service' -u 'xax-wifi@*.service'`. | Count associations and time to first encrypted input per slot for each handoff. Record partial metadata counts, including a missing terminator at `186/186`. Check `systemctl list-units --failed 'xax@*.service'` and the journal for exit failures. Each removal should stop the receiver unit cleanly. Both controllers should return to Wi-Fi after the final unplug without pairing or losing the network link. |
| Reconnect deadline | Turn off A, wait 20 seconds, then switch radios while B keeps playing. Leave A off for another 11 seconds. | A’s original reader closes about 30 seconds after A went offline. B keeps its device. Turning A on again creates a new gamepad. |
| Explicit override | Use a distinct computer-card profile with `--wifi-only`, then plug and unplug a dongle. | The computer card stays selected. A second session cannot advertise the same identity. |
| Input and rumble isolation | Open each gamepad in a separate `evtest` terminal. Hold a button on A while moving a stick on B, then release and swap roles. Send rumble to A and B in turn. | Each terminal shows its own controller’s actions, including the button release. Only the selected controller vibrates. |
| Long rumble | Play a continuous gamepad effect and stop it after one second. Repeat with a long finite effect and with an in-place update to zero strength. Try both a receiver and a shared station. | Sustained vibration continues through renewals. No stale commands restart the motors after a stop. Check missed stops separately from intentional diagnostic pulses. |
| Tray Wi-Fi settings | With the card service off, change modes, cancel an authorization prompt, then enable the service. Switch between Shared and Dedicated with Wi-Fi connected. Disable the service and log in again. | Cancelling leaves the settings unchanged. Dedicated waits for a disconnect and Shared can start on the active connection. The mode survives disabling the service. USB still takes priority. |
| Desktop tray | With A and B connected, disable **Controller rumble** on A. Toggle **Global rumble** off and back on, then test both pads. Select **Turn off controller** on A, wake A and check its settings. | Only B can vibrate. The badge goes from 2 to 1 and back to 2. B keeps working. A reconnects without pairing and still has rumble disabled. |
| Input latency under load | Run `xax status 1 --watch` and `xax status 2 --watch`. Move both sticks continuously until each slot shows 256 driver delay samples. Tap buttons rapidly on both pads and repeat with rumble active. | Both slots keep reporting and each press and release reaches the correct event device. Record p50, p95 and maximum driver delay for each slot with and without rumble. Compare repeated runs on the same hardware and workload. Exclude idle gaps from the comparison. |
| Reconnect during play | Turn A off during rumble while continuing to play on B. Wake A and repeat with the roles reversed. | The other player keeps control throughout. The returning controller works without pairing again. Two gamepads remain active, with no stuck input or rumble. |
| Interrupted reconnect | Keep playing on B. Wake A, briefly interrupt its power during identification or authentication, then wake it again. Watch `xax status --watch` and the service log. | A completes encrypted discovery and delivers fresh input without pairing again. B keeps its event device and continues reporting input. The adapter does not reset. |
| Stick movement during startup | Reconnect a saved original Xbox One controller at rest. Repeat with the same controller while circling a stick continuously from power-on through the first ten seconds. Repeat while the second controller is active. | Both runs finish authentication on the first association. No input reaches Linux before protected discovery. Check that the moving stick delivers fresh reports afterward and the second controller stays connected. |
| Setup timeout recovery | If a saved controller stalls, record its last successful step, any transfer byte counts, the failure reason, next association and first input in `journalctl -b -t xax -o short-precise`. | A metadata timeout, security timeout or invalid authentication response requests a fresh association for that controller only. Measure the retry delay separately from the successful handshake. Count input only after encrypted identification. |
| Wireless diagnostics | Run `xax status 1 --watch` and `xax status 2 --watch` in separate terminals during play. Leave the sticks at rest, move them, then reconnect the first pad and check both slots again. | Report timing follows delivered input independently of activity. The returning controller shows the disconnect reason, one more reconnect and an input gap after input resumes. The second controller keeps its own history. The diagnostic commands leave both input devices alone. |
| Connection health history | Play for 50 seconds without running status, then inspect `xax status 1 --json`. Disconnect A, check its empty slot, and reconnect it in a different slot. | The newest eight windows identify the channel and show rates and peak timings. The history follows A. No window spans the outage. Direct USB has no Wi-Fi wake measurements. |
| Driver and USB recovery | With both controllers paired, run the [warm restart test](#physical-warm-restart) with one controller awake. Then move the adapter to another USB port and wake both controllers. | The restart test passes. After the port change, both controllers reconnect and deliver independent input without pairing again. |
| Accessory use at rest | Leave the sticks and buttons untouched. Play desktop audio through the jack longer than the controller’s normal shutoff interval. Repeat with microphone recording alone. Stop both for ten seconds, then resume each separately. Finally leave both idle with the headset attached. | The controller stays connected during use. Audio counters stop advancing during the idle pause, and either direction resumes without replugging. After sustained inactivity the controller can shut off normally. |
| Per-controller sleep setting | While playing audio, run `xax keep-awake 1 off`. Check `xax paired`, reconnect the controller in a different slot, and check its tray menu. Turn the setting back on there. | Audio continues after switching the setting. Only the selected controller can now sleep during playback. The saved setting follows that controller and the tray reflects the change. |
| Headset mute | Play quiet audio while watching the microphone input meter. Check **Mute speakers**, then **Mute microphone**. Clear each in the same order. | Each checked stream goes silent independently. The other stream continues. Unmuting restores live audio at the previous volume without replaying buffered speech or interrupting the connection. |
| Sleep preparation without system suspend | With an active controller, record the channel and run `sudo systemctl start xax-sleep.service`. Check the service log and turn the controller back on. | The controller powers off. Xax releases the sleep lock, restarts on the previous channel if allowed, and delivers fresh encrypted input. This test does not establish system wake. |
| Suspend during pairing | With a saved controller connected, start `xax pair --wait` and suspend while the window is open. Repeat while a new invitation is pending. | The waiter reports cancellation. The receiver advertises a closed beacon and the saved controller can reconnect after resume. The unfinished invitation cannot admit a new controller. |
| Continuous wake | Test each supported original and slim revision separately. Suspend the PC with the adapter plugged in. Wait at least 30 seconds, then turn on a paired controller. Check the USB device number and wake policy before and after. Repeat without unplugging and try a manual resume. | The service reports a wake signal for a paired controller and resumes encrypted input. Manual resume restores input without a wake request. The same USB device returns with its original wake policy. |
| Native wake disabled | Install with `--no-native-wake` and run sleep preparation. | There is no driver detachment, RAM transfer or USB wake policy change. The session returns after resume. |
| Suspend and resume | Record `xax probe`, the host’s sleep mode and the transport. Suspend with a paired controller connected. Press the Xbox button. If the host stays asleep, resume it manually and still check input. | Record wake and reconnect separately. Wake passes if the Xbox button wakes the host. Reconnect passes if fresh encrypted input arrives after resume without pairing again. Record the time to first input. |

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
| Virtual gamepad names, handoff, input isolation and Elite Series 2 split input | `cargo test --locked --bin xax -- --ignored linux_two_gamepads linux_gamepad_reader_survives_handoff linux_elite_series_2_split_input` | Access to `/dev/uinput` and input event devices |
| Installer, removal and SteamOS migration | `bash tests/installation.sh` | Bubblewrap with user namespaces and rsync |
| Tray layout, themes, approvals, saved devices, renaming, headset controls, Wi-Fi, live status and reports | `bash tests/tray.sh` | Bubblewrap with user and network namespaces, dbus-run-session, Python 3 with D-Bus and GLib bindings. Uses a private session with simulated devices, a settings portal, a pseudo-terminal and stand-ins for dialogs and pkexec. |
| Fresh Wi-Fi pairing, lost replies, late association and encrypted reconnect | `cargo test --locked --bin xax -- pairing_retry pairing_station pairing_monitor duplicate_pairing_status explicit_delivery_failures missed_pairing_` | Simulated card and controllers with v1 and v2 authentication. Add `cargo test --locked --bin xax -- --ignored linux_wifi_filter` to check the packet filter on Linux. |
| Missed Wi-Fi encryption replies during pairing and reconnect, plus shared reception stalls | `cargo test --locked --bin xax -- encryption_reply encryption_retry duplicate_confirmations late_encryption_failures interface::health::tests` | Simulated devices and counters, no radio required |
| Receiver unplug, delayed setup and multiplayer isolation | `cargo test --locked --bin xax -- receiver_removal_requires security_request_retries retries_a_lost_read stalled_incoming_fragment idle_poll_ack retry_spaces_only receiver_setup_spacing late_confirmation_and_first_input` | Simulated USB replacement, partial transfers, missing terminators, late acknowledgments, busy transmit queues and protected input. No hardware required. |
| Slim receiver TX padding and Elite Series 1 poll timing | `cargo test --locked --bin xax -- slim_monitor slim_elite_late_miss encryption_feedback diagnostic_setup_ receivers_preserve_delivery` | Compares protected discovery, input, retries and shutdown against other receiver and card policies. No radio required. |
| Protected metadata retry order | `cargo test --locked --bin xax -- metadata_retry::` | Checks all three normal retries, one idle fallback, the reply deadline and cases that must skip the fallback. |
| GIP commands and accessories | `cargo test --locked --bin xax -- extensions::tests accessory_power keep_awake idle_audio playback_catches_up microphone_reader sleeping_peer_discards sequenced_motors_commit extended_response_budget gamepad_emu late_volume partial_bulk_replies microphone_stall capture_before_volume headset_diagnostics` | Checks extended replies, sequencing, vendor data, preferred types, power and Guide LED commands, wheel settings, arcade buttons and headset diagnostics with simulated devices. |
| Sustained input, rest, return and release | `cargo test --locked --bin xax -- guided_input_requires guided_pairing_and_reconnect extended_gamepad protected_capability_errors elite_main_and_split synthetic_elite_paddle` | Simulated controllers and encrypted packets. See [Simulated Wi-Fi radios](#simulated-wi-fi-radios) for the optional metadata fixtures. |
| Multi-controller direct replies and setup handoff | `cargo test --offline --locked --bin xax -- reply_routing` | Simulates Xbox One and Series X|S on generic cards and the MT7922 with presets off. Covers overlapping sequences, live profiles, per-controller fallback, simultaneous commands, reconnects, power management and pairing. See [direct empty replies](WIFI.md#direct-empty-replies) for hardware checks. |
| Accessory hotplug during direct replies | `cargo test --offline --locked --bin xax -- reply_routing::accessories headset_hotplug` | Interleaves protected keyboard, microphone and gamepad packets. Checks approval, stereo deadlines, rumble, late capture after unplug and reattachment while a second controller keeps its entry. |
| Two controllers during headset playback | `cargo test --offline --locked --bin xax -- reply_routing::accessories crowded_playback microphone_jitter only_standalone_playback` | Replays Series idle and return intervals and the initial 122 + 114 byte metadata transfer from two scrubbed captures. The Xbox One headset, message bodies, missed wakes, lost ACK and sustained movement after the captured return are simulated. Checks separate queues, format retries, accessory failures, active input and recovery after a simulated link timeout. This cannot measure RF interference or audible quality. |
| Returning from rest and retaining learned timings | `cargo test --locked --bin xax -- return_timing recovery::tests wifi::profiles::tests` | Simulated 4, 8 and 12 ms clocks with fast, late and missing transmit feedback. Checks host-managed cards, driver-managed delivery, receivers, command priority and profile persistence. |
| Multiplayer error isolation, slow station setup and maintenance | `cargo test --locked --bin xax -- shared_repeat_refusal peer_management_refusals refused_controller_output pending_station slow_maintenance` | Simulated controllers. The tests hold work in progress and check the next encrypted input report. |
| Wi-Fi role selection and replay | `cargo test --locked --bin xax -- dedicated_go_can_start_guided_trials schema_one_preserves replay_preserves_a_station_only shared_replay_uses` | Checks Wi-Fi Direct, a separate channel for a station restricted from initiating transmissions, and older recordings. |
| Recovery after driver refusals and Wi-Fi transitions | `cargo test --locked --bin xax -- second_controller_refusal idle_scan_skips scan_recovery scan_restart_after saved_shared_poll_stalls` | Includes a partial AP start, a change in channel permissions, interrupted cleanup, the original pairing deadline and continued input for the first player. |
| Forgetting learned settings | `cargo test --locked --bin xax -- unpair_discards re_enrollment` | Checks fresh enrollment in a running session and after reopening the saved preferences. |
| Automatic watcher and diagnostic handoff | `cargo test --locked --bin xax -- --ignored linux_status_watcher linux_status_diagnostic_pause` | Linux abstract Unix sockets. `tests/wifi-toggle.sh` checks shutdown, network cleanup and restart with a simulated service manager. The tray test compares the menu, CLI and JSON during a failed start. |
| Wi-Fi CLI, pairing and unpairing on an isolated profile | `cargo test --locked linux_status_wifi -- --ignored` | Linux abstract Unix sockets, no physical radio needed |
| Computer Wi-Fi toggle, controller continuity, band preference, scan timing, crash cleanup and systemd links | `bash tests/wifi-toggle.sh` | Bubblewrap with user and network namespaces, systemd utilities, dbus-run-session and Python 3 with D-Bus and GLib bindings |
| Shared radio checks without hardware | `bash tests/wifi-isolate.sh --check` | Cached Rust dependencies and Python 3 |
| Wi-Fi compatibility, MT7922 safeguards and simulated driver failures | `bash tests/wifi-hwsim.sh --check` | Cached Rust dependencies. No radio or elevated privileges required. |
| Saved controller polls without Hello | `cargo test --offline --locked --bin xax -- pre_hello generic_poll_recovery` | Simulates missed host replies, one U-APSD trial, verified encrypted input and cases that must keep host delivery. |
| Linux packet filters, exact monitor writes and kernel receive timestamps | `cargo test --offline --locked --bin xax -- --ignored linux_wifi_filter linux_wifi_observer` | Local Unix datagrams with `SO_ATTACH_FILTER` and `SO_TIMESTAMPNS`. No radio required. |
| Headset playback, capture and mixing | `bash tests/headset-audio.sh` | PipeWire with the pipe-tunnel module, pw-cli with --monitor, pw-dump, pw-link, WirePlumber 0.5+ and dbus-daemon |

### Accessory hotplug during direct replies

Use two saved gamepads on a [direct-capable Wi-Fi card](WIFI.md#direct-empty-replies). Start with accessories detached and run the [cold timing comparison](WIFI.md#comparing-recovery-without-controller-presets) with presets and stored offsets disabled. Circle both sticks until both slots confirm direct replies. Check `xax wifi export-timing INTERFACE` before, during and after each attachment.

1. Attach one accessory at a time. Check that the other gamepad continues to deliver reports. For a Chatpad, check key delivery and revocation. Check that typing or microphone packets alone cannot confirm direct timing.
2. For mono or stereo playback, check that only the affected slot reserves command delivery and stops advertising a direct profile. Check `xax status SLOT` for submitted and dropped periods. Test mute and volume with the headset off your ears. Read back supported values with `xax control ADDRESS mixer`.
3. Disconnect the accessory and move both sticks again. Check both slots for fresh input and renewed confirmation. Check for retries, reconnects and long report gaps in each movement period. Confirm that the cold comparison left the saved offsets unchanged. Repeat after a rest and on a connected Wi-Fi network before drawing conclusions about shared airtime.

### Series controller startup

A saved Xbox Series X|S controller (`045e:0b12`, firmware 5.9.2709.0) connected on channel 44 through an original receiver (`045e:02e6`, `mt76x2u`). An initial two-second input check recorded 260 reports. That short check missed an idle disconnect. Without acknowledgments for protected command `0x1f`, the controller retried and stopped polling about 8.4 seconds after the encryption reply.

In a second check with acknowledgments enabled, the first encrypted input arrived 12.2 seconds after the encryption reply. The same association delivered 387 input reports.

Rapid stick movement exposed a separate problem. Three checks ended in a disconnect after 386, 402 and 360 reports. Answering every wake and omitting the second START each failed to prevent it. After Xax accepted the queued [Xbox destination address](WIFI.md#what-the-controller-expects), the same controller delivered 531 reports on one association and stayed connected through the idle portion of the check. Address rejections fell from 18–22 per trial to zero. The check stopped automatically and restored the service.

With the updated service, the saved controller registered with Linux 1.03 seconds after association. Its first input arrived 115 seconds after association. Two later disconnects after movement showed that accepting queued messages alone did not resolve the issue.

With the More Data timing change, a longer test delivered 1,353 main reports on one association. All 23 periodic requests arrived once each, including during rapid input. The trial continued into idle time and finished automatically.

In a follow-up with the same fix installed, Xax registered the controller 1.03 seconds after association, 600 ms before the first main input report. The combined button and stick check delivered 5,732 reports with zero reconnects. The link was still up 21.7 seconds after the final report. These hardware results cover a saved Series controller on the original receiver. Fresh pairing and other controller models still need hardware verification.

### Simulated Wi-Fi radios

The `extended_gamepad` tests cover command lists, authentication version, protected replies, first report length and Active status at rest. They check acknowledgments of idle requests during discovery and after START. The sustained Series test interleaves queued requests and Guide events with 1,500 reports at 125 Hz. It then releases the controls, simulates 200 idle wakes and 12 idle requests, resumes for 500 more reports and checks the final release. A lost query retries only Get Capabilities and leaves a second controller connected.

The [guided input tests](src/session/wifi/tests/input.rs) exercise a short burst, interrupted movement, wrong sizes, a held control, missing rest, missing return and a missing release. Only a complete run passes. With the local One S 3.1 and Elite Series 2 4.8 fixtures, `cargo test --locked --bin xax -- --ignored recorded_v2` also runs pairing and reconnect against fingerprint-checked metadata. The motion and idle traffic is simulated.

The [metadata retry tests](src/session/wifi/tests/metadata_retry.rs) use the first poll of each recovery round from two original Xbox One recordings on the original adapter. Those connections needed one and two normal retries respectively. The tests simulate the remaining wake windows and metadata, plus two slim receiver scenarios. A controller that needs the third START must still connect. A controller that missed both initial Identify packets and answers only while idle must get one last chance after the normal sequence expires. No failing Elite Series 1 trace confirms that behavior yet.

The [receiver setup tests](src/session/wifi/tests/discovery.rs) model an Elite Series 1 on channel 1 with a synthetic 286-byte descriptor. They supply the negotiated key and compare submitted frames and rates with diagnostics on and off. They also check a silent timeout, a reconnect, rejected frames and replay protection with another controller connected. The late-reply test uses the ordering observed on a successful original receiver and Xbox One recording on channel 1. All three commands left the host queue within 16.2 ms and the observer first saw the reply at 25.6 ms. The test injects a missed reply at 26 ms on a simulated slim receiver. The older slim receiver report lacks a TX trace, so the cause of that disconnect remains unconfirmed.

When adding a card-specific rule, register it in [hardware.rs](src/session/wifi/hardware.rs) and keep the driver and device matches in the corresponding [vendor module](src/session/wifi/hardware/). Test the matching device, a similar device that must stay unaffected and missing capabilities. Run `bash tests/wifi-hwsim.sh --check` to check the result through role selection, reporting and simulated controller sessions.

The generic card simulations cover pairing and reconnect on eleven controller profiles, including an unlisted product. Shared cases exercise AP and group owner settings on channels 6, 36 and 161, both on the first try and after two missed pairing replies. Separate tests cover sustained polling without Hello, rate selection in the queued Identify retry, delivery changes across associations, ambiguous station creation, continued encrypted input from player one after player two’s response was refused, and saved settings across restarts. Run `bash tests/wifi-pair.sh --check` for the release build or `bash tests/wifi-hwsim.sh --check` for the full offline Wi-Fi suite. These simulations cannot establish how a physical card behaves during simultaneous controller and internet traffic.

To see the [pre-Hello recovery](WIFI.md#automatic-setup-on-computer-cards) in the log, run `cargo test --offline --locked --bin xax pre_hello_stalls_recover -- --nocapture`. The simulated controller sends 7,400 polls at 8 ms intervals on each failed association. The test advances the setup deadline after 59.2 simulated seconds. Expect two attempts at the requested rate, one at driver-selected rates, then one fresh association with a driver queue. The separate `generic_poll_recovery` test carries this scenario through authentication, protected discovery and input on all eleven profiles. The simulation supplies Hello only after the driver queue is installed and a wake has passed without a host reply.

Run `cargo test --offline --locked --bin xax -- pre_hello_mt7922 failed_and_silent_associations` for the adapter regression checks. They exercise the three MT7922 PCI IDs, the original and slim Xbox receivers on Linux Wi-Fi and the original receiver on direct USB. They check disconnect frames, timeout messages and slot reuse. The Wi-Fi simulations also check host rates, station creation, channel changes and encrypted reconnect.

The Intel simulations select `iwlwifi` through the same rules as startup. For PCI `8086:43f0` they check host replies and driver-selected rates from the first poll through reconnect. One pairs a second controller on its first reply and checks that the other record survives. Another reproduces two missed replies, an association without Hello, a fresh sync, encrypted input and a reconnect. They also cover a busy AP, refused station setup, an unaffected second player, late ACKs, cancellation and the original time limit. A nearby device still uses driver delivery when station creation and AP-side U-APSD are available.

The offline `--check` suite covers split capability reports, per-radio frequency ranges and interface limits, station radio masks, AP and group owner selection, and beacon interval restrictions. It also replays protected input behind a 512-byte radiotap header and checks that a duplicate frame cannot deliver input twice. The separate Linux filter tests exercise the kernel's address checks at the 255-byte boundary and reject truncated frames and false address matches inside the radiotap header.

The suite compares setup, protected command and null frames across generic and reference cards, including a rejected submission. Synthetic HT, VHT and HE headers exercise delivery reports and protected input. Only generic cards accept padded Identify reports. A failed, stale or malformed report must leave the pending retry intact. The tests also check feedback under continuous input, single-use [timing samples](WIFI.md#measure-host-timing-on-other-wi-fi-cards) and cumulative counts after the sample window fills.

The offline tests check rejection counts and valid input after a rejected frame, sanitized [capability reports](WIFI.md#build-and-check-the-radio), and Linux extended errors with and without an echoed payload. On a Linux host with nl80211, run `cargo test --offline --locked --bin xax linux_wifi_setup_diagnostics -- --ignored` to check that extended errors are enabled only on the selected socket and disabled after setup. This test leaves radio settings alone.

The roaming tests start on 2.4 GHz and 6 GHz and put AP and group owner support on different physical radios. They check destination eligibility before signal strength, including stale or conflicting beacon intervals and cases with no permitted 5 GHz destination.

The private NetworkManager test replays a slow connection on channel 6 with two simulated controllers on channel 36. It checks delivery of subsequent encrypted input on both associations with Wi-Fi staying on channel 6 or moving to 161. The simulated supplicant checks profile locks and verifies that a live handoff uses cached results without pinning the new access point. Physical tests are needed to measure radio scheduling and input gaps.

To test real Linux packet sockets without a radio, run the following as a regular user with user namespaces and `ip` available. The test sends synthetic polls on private loopback, deliberately fills a small receive queue and checks timestamps, drop counts and counter reset. It refuses to run with other interfaces present.

```sh
unshare --user --map-root-user --net bash -ec '
    ip link set dev lo up
    cargo test --offline --locked --bin xax -- --ignored linux_wifi_packet_statistics
'
```

Inside a **disposable Linux VM** with no wireless hardware, no active NetworkManager and no existing simulator, run `bash tests/wifi-hwsim.sh --vm` as a regular user. The guest needs the build dependencies, Python 3, sudo, `iw`, `ip`, `hostapd`, `timeout`, `modprobe` and the kernel's `mac80211_hwsim` and `dummy` modules. The script builds Xax before using sudo. For a minimal guest, copy both executables into it and run `bash tests/wifi-hwsim.sh --vm PATH_TO_XAX PATH_TO_TEST_BINARY` as root.

Two simulated radios exercise dedicated startup, cleanup after a monitor name collision, acknowledged and unacknowledged management transmissions, and shared startup on channel 1. The peer sets the power-management bit, sends Hello and polls on traffic ID 1. Its monitor must receive a kernel-generated empty reply and the queued Identify on traffic ID 6. Reassociation checks that the old station was removed. The test checks station identity and carrier continuity and removes the simulator on exit. Physical firmware, controller pairing and input timing still require hardware tests.

### Check a running shared session

For a same-channel reconnect, record NetworkManager's selected frequency during activation as well as the final station frequency. An intermediate 6 GHz connection changes the test. Compare the Xbox AP and monitor indices, encrypted status, reconnect count and controller association logs. Record intervals between stick reports separately. A Linux input reader can stay open across a full radio restart.

`bash tests/wifi-toggle.sh` also replays a service restart during a lost Wi-Fi connection. On Intel `8086:43f0`, the station lost carrier before the update started. NetworkManager still reported an active connection for about 30 seconds. Xax then started independently on channel 36 while NetworkManager was looking for the network on channel 149. The next activation began 29.9 seconds after NetworkManager reported disconnection, shortly after Xax was stopped. The replay checks that Xax leaves the radio free through that interval and chooses shared mode once activated. It cannot establish what caused the original beacon loss.

Use `XAX_TEST_WIFI=INTERFACE cargo test --offline --locked --bin xax -- --ignored linux_wifi_station_selection` to check real interface discovery without altering the radio. The toggle and tray tests build a separate CLI in `target/simulated` that reads synthetic interface replies in a private system tree. The toggle test checks both systemd enablement links and rejection of an unrelated radio under the selected name.

To check actual hotplug on a test machine, enable an ordinary USB Wi-Fi card, unplug it, then boot without it. Insert it after boot and verify that the matching service starts. Unplug and reinsert it once more. Check that `xax wifi status` reports the expected mode and a saved controller delivers input. Disable the service while the card is absent and verify that reinsertion leaves it off. Keep a separate network connection for this test.

On a connected NetworkManager station, run `XAX_TEST_WIFI=INTERFACE cargo test --offline --locked --bin xax -- --ignored linux_wifi_activation_priority --nocapture` to check the active access point frequency and confirm that a stale disconnected plan cannot start. This check reads the station state and subscribes to D-Bus signals without creating interfaces.

With the selected card already sharing, run `XAX_TEST_WIFI=INTERFACE cargo test --offline --locked --bin xax -- --ignored linux_wifi_shared_reception --nocapture`. This reads nine seconds of station and Xax monitor counters and checks for advancing beacons or fresh observations of the associated access point. It does not request scans, transmit traffic or change the session. Test connectivity separately using the [Wi-Fi route checks](WIFI.md#checking-the-link).

To check [background scan timing](WIFI.md#background-scans-during-play), start `iw event -t` before turning on a saved controller. Confirm the service logs “Deferred periodic Wi-Fi scans” during pairing or setup. Cancel pairing with no controllers connected and check for restoration, then repeat through encrypted input. Observe at least two previous scan intervals with a strong station signal and record scan start and finish times alongside `xax status 1` wake gaps and Wi-Fi-bound gateway replies. Leave the desktop network picker closed. After the last controller disconnects, check for “Restored Wi-Fi background scan timing” and the return of the original cadence. A weak signal or a separate scan request can still trigger a scan. No forced scan, roam or service restart is needed.

### Startup while Wi-Fi is scanning

Run `cargo test --offline --locked --bin xax -- audio_split_busy audio_split_scan audio_split_requires audio_split_rechecks` for offline coverage of the busy wait, cache hits and misses, retry limit, timeouts and radio capability checks.

For a live survey, use an idle, connected 5 GHz station that supports two channel contexts with a Wi-Fi Direct group owner and a monitor. Build the test binary as a regular user with `cargo test --offline --locked --bin xax --no-run`. Use the executable path printed by Cargo in place of `TEST_BINARY` below. The test needs `CAP_NET_ADMIN` to request passive scans. They can briefly interrupt Wi-Fi or controller input. The test does not create a controller network, change the Wi-Fi connection or restart a service.

```sh
sudo env XAX_TEST_SPLIT_WIFI=INTERFACE TEST_BINARY --ignored --exact session::wifi::interface::discovery::tests::linux_wifi_busy_scan --nocapture
```

The test starts a passive scan on the station frequency if another scan is not already running. The first request to survey the alternatives must return `EBUSY`. Expect either reuse of fresh observations or one retry. Compare the output with `iw event -t` and check that the station frequency and carrier change count stay the same.

On a Killer AX1650s (`iwlwifi`, Fedora 45, Linux 7.3.11) with a group owner active, a passive scan of five channels took 6.33 seconds and exceeded the previous 3.5-second deadline. With the new deadlines a real station scan was already running. Xax waited 24.4 seconds, found no usable alternatives in the cache and retried once. Linux completed the scan of 36, 40, 44, 48 and 165 in 6.34 seconds. The planner selected 48 with an empty trial history. Wi-Fi stayed on 149 at 80 MHz with no carrier change. This checks discovery and selection only. The running controller network stayed on 149.

### Killer AX1650s on channels 149 and 36

On the same laptop, the installed service completed its startup survey in 805 ms on the first attempt. It started a 20 MHz group owner on 36 while the Wi-Fi station stayed on 149 at 80 MHz. A saved Series X|S controller (`045e:0b12`) and its wired headset connected. The controller reported inactive once and reconnected before measurement.

Across 141 samples spanning 140 seconds, the controller stayed encrypted. Neither channel changed and the station had no carrier transitions. Xax delivered 3,622 input reports. Linux emitted 367 gamepad `SYN_REPORT` events. Unchanged input need not produce a new Linux event.

| Playback interval | Input reports | Local drops / total periods | Drop rate |
| --- | ---: | ---: | ---: |
| 36 seconds of continuous stick movement | 3,581 (99.5 Hz) | 192 / 4,506 | 4.26% |
| 55 seconds at rest | 0 | 623 / 6,884 | 9.05% |
| Full 140 seconds including transitions | 3,622 | 1,361 / 17,499 | 7.78% |

Xax replaced 1,357 unsent periods and four expired. The previous shared-channel session on 149 had a saved loss score of 0.26%. The runs were sequential and lacked stereo acknowledgment coverage. The comparison measures local skips and cannot establish how many submitted packets reached the headset. PipeWire reported zero errors in 93 overlapping samples, and a 100-second Wi-Fi event watch saw no scan or roam.

At rest, gaps between controller wakes reached 40.4 ms, exceeding the [normal three-period stereo limit](WIFI.md#adaptive-wi-fi-stereo) of 24 ms. In a separate 16-second check, 137 gaps longer than 16 ms in the monitor receive counter had a median spacing of 102.7 ms. The station beacon interval was 102.4 ms. This is consistent with one radio dividing time between channels. Xax updates the public audio counters on a maintenance tick, so these samples cannot locate individual drops within a beacon interval.

### Killer AX1650s stereo recovery

On the same AX1650s, a temporary build selected 36 for the comparison while retaining the normal channel permission, concurrency and station checks. The release build still ranks channels automatically. Both tests used a single encrypted Series controller and a wired headset. A silent 48 kHz stereo stream kept playback active through application pauses.

With recovery enabled, Xax dropped zero of 7,370 periods during 59 seconds of stick movement (5,722 reports, 97.0 Hz) and zero of 6,871 periods during 55 seconds at rest. These steady intervals exclude startup and playback transitions. The first run recorded 36 local drops before the movement interval.

To isolate the effect on input, a second temporary build alternated three schedules during continuous stick movement on one connection. Each schedule ran for three measured windows of about five seconds each. The first 0.9 seconds after each change were excluded. The order was standard, off, delayed, off, delayed, standard, delayed, standard, off. The delayed variant gave real wakes up to 12 ms from the previous send to carry a single waiting period.

| Schedule | Local drops / periods | Assisted sends | Input reports/s | Longest input gap |
| --- | ---: | ---: | ---: | ---: |
| Recovery off | 118 / 1,883 (6.27%) | 0 | 97.30 | 34.71 ms |
| Standard recovery | 0 / 1,883 | 1,272 | 97.51 | 34.46 ms |
| Delayed recovery | 0 / 1,882 | 234 | 97.59 | 34.29 ms |

The standard schedule matched 1,882 successful acknowledgments during its windows with no reported failures. Assisted sends count toward the submitted total. Both recovery schedules kept input rates and gaps close to the original schedule, so Xax retains the existing timing. Wi-Fi stayed on 149 with no carrier change. The controller stayed on 36 without reconnecting. PipeWire reported two errors after the comparison ended. These measurements cover delivery to Linux and local playback scheduling. They cannot establish what the listener heard.

**Heavy Wi-Fi traffic can still interrupt playback.** Later on the same connection, the controller was at rest and recovery was enabled. Both channels stayed unchanged. Traffic varied independently of the test, so these observations cannot establish a bandwidth threshold.

| Interval in time order | Incoming Wi-Fi traffic | Matched acknowledgments / submissions | Local drops / periods |
| --- | ---: | ---: | ---: |
| 40 seconds | 26.8 MB/s | 381 / 1,189 | 3,817 / 5,006 (76.25%) |
| 40 seconds | 14.7 MB/s | 4,575 / 4,998 | 10 / 5,008 (0.20%) |
| 30 seconds | 29.4 MB/s | 594 / 1,013 | 2,734 / 3,747 (72.97%) |

Wake gaps reached 206 ms in the first interval. Missing or late reports cannot authorize an extra send. PipeWire also reported errors outside the controlled input comparison.

Run `cargo test --offline --locked --bin xax -- monitored_split_ native_stereo_ audio_split_allows_only_session_local` to check missed wakes, missing reports, driver-managed delivery, receiver exclusions and ordinary single-channel behavior.

### Two saved controllers on a separate channel

With Wi-Fi on a supported 5 GHz channel, run `bash tests/wifi-split.sh INTERFACE --probe` as a regular user. This read-only check simulates a restriction on starting 5 GHz networks inside the test process. It checks whether Xax can keep the station connected and choose a permitted 2.4 GHz channel for the Xbox group owner. Linux channel permissions stay unchanged.

To test the radio, start with the Xax Wi-Fi service running and both saved controllers powered on. Run `bash tests/wifi-split.sh INTERFACE --live`. The script uses sudo to stop that service temporarily and restores it on exit. This interrupts controller input, and sharing the radio can disrupt network traffic. Pairing stays closed. The test allows 60 seconds for both controllers to deliver encrypted input and stay connected together for three seconds. It checks the station channel and carrier change count afterward. Logs are saved in `target/wifi-split-*.log`.

On Intel `8086:43f0` with Wi-Fi on channel 149 and Xbox Wireless on channel 1, one of two saved `045e:02d1` controllers stalled repeatedly during authentication. After [adjusting the timing of setup requests](WIFI.md#what-the-controller-expects), both delivered encrypted input. One needed an automatic retry. The trial took 20.47 seconds including the three-second check, with no carrier change. This short test covers reconnects. It does not measure sustained input or network performance.

### Original Xbox receiver and shared Intel handoff

On Linux 7.3.9, two saved `045e:02d1` controllers moved between an original `045e:02e6` receiver on channel 6 and an Intel `8086:43f0` card on shared channel 149. Before the removal fix, both unplugs left failed receiver units. All five removals across three revisions with the fix stopped the receiver service cleanly. The station's carrier change counter stayed constant.

A quick replug on the second revision exposed stalled metadata at 58 and 186 of 186 bytes. The final build adds an early acknowledgment on an idle poll. In one simultaneous handoff on that build both controllers delivered encrypted input on their first association in 2.13 and 2.14 seconds. Both returned to Intel within 9.52 seconds of unplug. That run did not reproduce the earlier stall. The `idle_poll_ack` tests cover the missing terminator and repeated polls in software.

On 2026-12-23 with Xax 0.6.0, each controller delivered about 124 reports/s during stick movement on shared Intel channel 149. In one round trip, both resumed input about 10.1 seconds after Xax detected the original Xbox receiver on channel 6 and 9.4 seconds after unplug. Both Linux input device paths stayed the same. During a separate power cycle of the second controller, the first delivered 1,554 reports over 12.7 seconds and stayed connected. The Wi-Fi service recorded zero restarts. This run did not cover unplugging a USB Wi-Fi card.

### MT7922 Xbox One reconnect and Series headset

On the MT7922 (`14c3:0616`, `mt7921e`) with Wi-Fi on 149 and Xbox Wireless on 36, an original Xbox One (`045e:02d1`, firmware 1.1.279.2) sometimes left before its first poll. A saved reassociation 1.82 seconds after a power-on request completed discovery and delivered protected input. Another attempt reached Hello and timed out during authentication. Count early departures separately from setup timeouts and losses after input starts.

In a later startup the Xbox One joined 14.94 seconds after the Xbox network opened and left about 2 ms later. The 100 ms maintenance check missed the association and Xax switched to 149 less than a second later. Run `cargo test --offline --locked --bin xax -- split_startup early_xbox_one_departure split_stereo_keeps_the_second audio_split_tries_another` to replay the gap, check that probes cannot extend it and exercise the [bounded retry](WIFI.md#recovery-and-interference), stereo queue and channel choice.

With the updated build and a Series X|S connected first, Xbox Wireless stayed on 40 throughout 28 early departures by the Xbox One. It took 83.4 seconds from the first logged association to input. In a 55-second sample the driver reported acknowledgments for 18 of 18 association responses and 36 of 46 reassociation responses. Some reports arrived after the controller had already left. These counts include duplicate responses. A positive status alone cannot establish when the controller processed a reply.

For the input comparison, keep the Series X|S (`045e:0b12`) still, play 48 kHz stereo through its wired headset (`045e:02f6`) and circle the Xbox One stick. A temporary build alternated the previous schedule (A) and the [limited stereo queue](WIFI.md#stereo-on-the-mt7922) (B) on one connection using 149 + 36. The eight seven-second sections ran in order A B B A B A A B. Both schedules used automatic rates. Count delivered Xbox One reports within each section excluding the first 200 ms and last 50 ms. Count audio over the full sections.

| Measurement | A | B |
| --- | ---: | ---: |
| Reports per second | 57.10 | 65.88 |
| Median gap | 12.15 ms | 11.22 ms |
| 95th percentile gap | 41.54 ms | 34.60 ms |
| 99th percentile gap | 65.77 ms | 76.01 ms |
| Gaps over 50 ms | 36 | 39 |
| Locally skipped stereo periods | 101/3,499 | 82/3,498 |
| Negative stereo reports / matched reports | 14/3,393 | 11/3,414 |

The Series sent no gamepad reports during the comparison. Typical input delivery improved in this short run, while the longest delays persisted. These measurements cannot establish button-to-screen latency or sound quality at the jack. On 149 + 40, two active Xbox One windows with 64 and 106 ms wake gaps also triggered a degraded rating while playback was paused. Ordinary gaps on the idle Series did not contribute.

In a longer check of B on 149 + 40, the listener reported crackling and interruptions. Across 64 one-second intervals with at least 30 Xbox One reports, Xax skipped 736 of 7,996 periods (9.2%). It sent 7,076 of 7,260 periods between controller wakes. It also skipped 481 of 6,047 periods (8.0%) in intervals without Xbox One input. The Xbox One timed out three times during the 245-second sample. The Series stayed connected. The earlier 149 + 36 session with A skipped 348 of 8,000 periods (4.4%) during active input. The channel, signal and traffic differed between these longer runs. Xax keeps the previous schedule on separate channels. Repeat on the same channel for several minutes and check both audio quality and reconnects before adopting a tighter limit.

Restoring A on 149 + 40 still produced 834 local skips in 8,742 periods (9.5%) during 70 active seconds and an Xbox One timeout. The preceding session had saved a full playback measurement of 6.56% loss on 40. It still outranked older failed trials on 44 and 48 after their cooldown expired. The `audio_split_prefers_a_clear_alternative` test uses the observed channel history and simulated equal loads to check the next startup. It also checks that Xax can still use 40 when the alternatives are busy or unavailable.

The next startup selected 149 + 48. In 17 seconds with at least 30 Xbox One reports per second and no Series reports, 241 audio periods were replaced before submission and three expired (244/2,128 or 11.5%). The Xbox One had wake gaps of 140 and 160 ms during movement. Later it timed out and took 84 seconds to deliver input again. The Series remained connected. The short sample, weaker Series signal and higher monitor traffic limit comparison with 36.

Run `cargo test --offline --locked --bin xax -- audio_split_failed_setup_preserves audio_split_keeps_setup_cooldowns` to check the effect of a silent startup and an unsuccessful controller join on a previous measurement. The replay uses representative loss rates of 1.98% on 36 and 6.56% on 40 and equal scan results. Check selection just before and after the 30-minute cooldown, then verify the original playback observations still expire on time. The recording has no copy of the exact score saved for 36 before the unsuccessful starts.

### Separate-channel stereo timing

On the MT7922 (`14c3:0616`, `mt7921e`), Wi-Fi stayed on 149 and Xbox Wireless on 44. A Series X|S played 48 kHz stereo through the jack while the player moved the original Xbox One stick. Both pads stayed connected through eight ten-second sections. A temporary build ran A B D C C D B A with automatic playback rates. A used ordinary timing. B allowed a wait of up to 2 ms for a previous stereo transmission. C shortened the other pad's optional empty reply interval from 62 to 24 ms and requested single attempts. D combined the changes.

| Schedule | Xbox One reports/s | p95 gap | p99 gap | Skipped periods | Negative / matched TX reports |
| --- | ---: | ---: | ---: | ---: | ---: |
| A | 59.89 | 35.26 ms | 56.72 ms | 40/2,492 | 9/2,453 |
| B | 60.34 | 35.29 ms | 59.93 ms | 18/2,519 | 12/2,501 |
| C | 55.85 | 41.65 ms | 59.94 ms | 240/2,494 | 4/2,244 |
| D | 59.56 | 36.09 ms | 53.51 ms | 218/2,501 | 6/2,278 |

Input excludes the first 200 ms and last 50 ms of each section. Audio uses whole sections. B held only 39 periods in the sampled interiors. The shorter reply interval coincided with 458 skips in 4,995 periods versus 58 in 5,011 at ordinary spacing. Xax retains both stereo slots and the original reply spacing on this card.

Within A and B, separate runs by requested rate and exclude 130 ms at each end of each run to allow for the 100 ms sampling interval. At 24 Mb/s the Xbox One delivered 52.24 reports/s with a 43.03 ms p95 gap over 14.72 seconds. At 36 Mb/s it delivered 65.30 reports/s with a 33.67 ms p95 gap over 23.57 seconds. The driver reported 0/1,783 and 18/2,943 negative statuses respectively. Xax selected rates in response to conditions. These observations informed the [guarded retry](WIFI.md#stereo-on-the-mt7922). They do not measure its effect, button-to-screen latency or audible quality.

Run `cargo test --offline --locked --bin xax -- stereo::airtime peer::stereo split_stereo` to check the retry, feedback loss, renewed skips, idle input, rejoining and both driver slots. Generic and Intel host-managed simulations supply input and TX timings independently. They check that adaptive timing on a monitored second channel requires measured input improvement, reverts on regression and preserves all 125 periods per simulated second. For hardware verification, compare several minutes on the same channels with the same movement and playback. Count active report gaps, audio skips, negative and missing TX feedback and disconnects separately. Check the sound at the jack.

### Xbox One rumble during Series stereo

On the MT7922 (`14c3:0616`, `mt7921e`), Wi-Fi and Xbox Wireless shared channel 149. A Series X|S (`045e:0b12`) played stereo through its jack. The player circled the stick on an original Xbox One (`045e:02d1`). A temporary build alternated six schedules and then reversed their order during the same 90-second connection. Each schedule had two 2.2-second sustained effects and two bursts of identical 120 ms effects restarted every 25 ms. Both controllers stayed connected. The Series sent no gamepad input.

| Schedule | Motor writes | Empty replies | Skipped stereo periods | Negative / matched stereo TX reports | Linux input frames/s | p95 gap | p99 gap | Gaps over 50 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Previous behavior | 188 | 369 | 396/1,003 (39.5%) | 1/546 | 68.0 | 32.72 ms | 45.23 ms | 2 |
| Keep headset pacing, space optional replies by 27 ms | 195 | 110 | 197/998 (19.7%) | 2/791 | 77.3 | 26.76 ms | 35.18 ms | 0 |
| Keep pacing, 62 ms, combine identical extensions | 102 | 24 | 73/1,002 (7.3%) | 4/928 | 75.7 | 25.99 ms | 35.21 ms | 0 |
| Keep pacing, 112 ms, combine identical extensions | 103 | 16 | 79/989 (8.0%) | 3/905 | 73.8 | 27.85 ms | 40.70 ms | 2 |
| Ordinary headset pacing during removal, 112 ms, combine extensions | 97 | 15 | 88/994 (8.9%) | 2/907 | 66.7 | 32.68 ms | 51.16 ms | 7 |
| Keep pacing, 112 ms, send all extensions | 189 | 28 | 150/979 (15.3%) | 4/828 | 79.2 | 25.08 ms | 34.75 ms | 0 |

The selected 62 ms schedule reduced skips during sustained rumble from 179/508 to 21/495 and during rapid refreshes from 217/495 to 52/507. Across all schedules the quiet windows before the bursts had 63 skips in 2,453 periods (2.6%). The 112 ms schedules offered no consistent advantage. Keep normal radio retries on motor commands and the existing automatic playback rates.

Count from 150 ms to 2,150 ms after onset, rounded to the nearest 100 ms sample. Count gaps between consecutive Xbox One `SYN_REPORT` timestamps within each window. Skips are superseded or expired periods divided by those periods plus submissions. TX reports can arrive in a different window or be missing. The samples cover about eight seconds of rumble per schedule. They measure local delivery and input cadence. They cannot establish physical input latency, vibration continuity, audible quality or performance on other cards and channels.

Run `cargo test --offline --locked --bin xax -- reply_routing::accessories::rumble motor_renewal shared_xbox_one_input` for simulated input delivery, command expiry, retries, motor patterns, station restoration and headset removal. Repeat the hardware comparison with the game closed so it releases the force-feedback slot. Check the sound at the jack and the motor response to changes and stops. Record separate-channel results independently.

### MT7922 channel proximity

On Fedora kernel `7.3.11-300.fc45.x86_64`, the MT7922 (`14c3:0616`, `mt7921e`) kept an 80 MHz station on 149 and a 20 MHz Xbox group owner on either 165 or 36. One Series X|S (`045e:0b12`, firmware 5.9.2709.0) used a saved pairing. A temporary instrumented build recorded monotonic timestamps in memory and restricted the experiment to permitted channels. Checks of both operating frequencies and station carrier ran once per second. Ethernet carried the default route. Probes used 256-byte payloads through the Wi-Fi gateway every 53 ms.

| Measurement | 149 + 165 | 149 + 36 |
| --- | ---: | ---: |
| Setup packet and poll gaps, median / p95 | 7.97 / 12.80 ms | 7.98 / 13.22 ms |
| Gateway replies during setup | 449/449 | 448/449 |
| Gateway round trip during setup, p95 | 6.85 ms | 6.61 ms |
| Early wake gaps, median / p95 | 8.02 / 9.49 ms | 7.96 / 9.80 ms |
| Settled idle wakes per second | 13.0 | 13.0 |
| Settled idle wake gaps, median / p95 | 65.96 / 129.94 ms | 65.94 / 129.67 ms |
| Gateway replies in the resting trial | 374/374 | 374/374 |
| Gateway round trip in the resting trial, p95 | 6.82 ms | 5.38 ms |

For setup, the order was 36, 165, 165, 36. Pool gaps within each initial 2.5 seconds of controller traffic, excluding waits between runs. Probe the gateway for 12 seconds starting one second after the Xbox session opens. Only one of these four runs reached input readiness. An earlier comparison in reverse order also lost one established connection and had two setup timeouts.

After [recovering the radio](WIFI.md#observed-sharing-failures), both resting trials completed on their first association, first 165 and then 36. Each ran for 22 seconds from gamepad readiness. Compare seconds 1–8 for fast polling and 12–21 for idle. Neither idle window contained input. The early sample on 36 included a 217.5 ms gap followed by two input reports. The longest early gap on 165 was 23.9 ms. The automatic selector picked 48 before each test override. The driver supplied no usable off-channel airtime deltas.

These short samples show no consistent advantage for the closer channel. They cannot isolate frequency separation from changing interference, establish sustained gameplay latency or reproduce a heavy download on another computer.

### MT7922 reconnect during activation

On Fedora 45 with kernel `7.3.9-300.fc45.x86_64` and NetworkManager 1.58.1, three reconnects released the Xbox AP at `PREPARE` (state 40). Each station association then used the original 5805 MHz channel. The log recorded no candidate frequency at the point of release.

`bash tests/wifi-toggle.sh` reproduces that early release on the old code using a private NetworkManager bus. The simulated station proposes 2437 MHz, 6135 MHz or no AP, requests saved credentials and associates on 5805 MHz. The Xbox session should remain active. A different or unknown frequency at IP configuration or activation must end the session. If configuration lasts a second, Xax checks the current candidate before allowing more time.

With the updated Xax 0.5.1 release build, one saved Xbox One controller (`045e:02d1`, firmware 1.1.279.2) used the MT7922 (`mt7921e`) in shared mode. Ethernet stayed connected. NetworkManager rejoined the saved network without an explicit AP selection and reported 5805 MHz throughout activation. All 171 idle samples stayed encrypted with unchanged AP and monitor indices and no increase in reconnect count. A scan coincided with a 162 ms wake gap. This run checked session continuity only.

During an earlier active trial, controller traffic stopped for two seconds before Wi-Fi reconnected and Xax released the session. The same timeout occurred with Wi-Fi connected throughout. Temporary counters showed no controller data or polls reaching Xax during the gaps. Trials with both 30 ms and 62 ms between empty replies saw timeouts. The cause remains open.

### Isolate a shared Wi-Fi receive stall

**This test can leave the selected Wi-Fi card stalled.** Keep independent access to the computer. Turn Xax Wi-Fi off, stop any foreground sessions, unplug Xbox receivers and leave controllers off. Use a NetworkManager Wi-Fi connection with a private IPv4 gateway that answers ping. Run `bash tests/wifi-isolate.sh INTERFACE` as a normal user. Only the hardware check runs with sudo.

Install the current [udev rules](packaging/80-xax.rules) before testing with NetworkManager. The test uses the [normal sharing setup](WIFI.md#internet-on-the-same-radio), including the selected AP role and a temporary move from 6 GHz if needed. It holds each configuration for 140 seconds on the same station, starting with the station alone, then adding the closed Xbox AP alone, the passive monitor alone, and finally both. Each phase releases its temporary interfaces before the next. No controller traffic is generated and the test never opens a pairing window.

The test pings the Wi-Fi gateway through the selected interface every ten seconds. A missed reply triggers two quicker checks. Three consecutive misses stop the test and suppress the return roam. Ctrl-C also ends the test. Save the first failing phase and the last few lines of output. The optional `qN` values show the queued count, head and tail of each driver receive queue when mt76 exposes them. There is no need to enable debugfs. A pass covers these idle configurations only. Assess controller traffic and sustained Wi-Fi use separately.

### Wireless wake listener

After building Xax, run `bash tests/wake-listener.sh --check` for offline checks. The script uses the cached Rust dependencies, a C compiler and Python 3. The installed service embeds the receiver image. The harness also links the same [listener](firmware/wake/listener.h) into a host test program. Checks cover the active beacon slot, saved addresses, invalid profiles, malformed frames, MT76 receive errors, USB permission changes, the five-millisecond idle threshold and cancellation of pending requests. The [continuous receive simulation](tests/wake-rx.c) advances three days of 100 TU beacons in both quiet and busy conditions, including clock wraps and counter saturation. It tests each of two saved controllers separately. It also checks manual resume, missing beacons and denied wake permission. A separate [USB register simulation](tests/wake-usb.c) checks control transfers, canceled requests, lost authorization, timing and the single resume pulse.

To check an Xbox receiver on `mt76x2u` with its installed service running, close pairing and substitute its USB port from `xax status`. Run as your normal user. Controllers can stay connected.

```sh
bash tests/wake-listener.sh --inspect PORT
```

This uses sudo to read the dongle's MAC controls, beacon timer and first beacon slot. It compares them with the live AP and prepares the listener with the saved controller addresses. It leaves the service, radio and wake settings alone. A changing channel or a pairing window can invalidate the sample. No USB wake signal is sent.

For a separate discovery test, record the USB port and channel from `xax status` with a saved controller connected. Turn off all controllers on that receiver and close pairing. Run the following as your normal user, substituting the recorded values.

```sh
bash tests/wake-listener.sh PORT CHANNEL
```

The script uses sudo to pause just that receiver's idle Xax service and run the test. It verifies the closed beacon in the dongle's memory before prompting you. Turn on one saved controller then and leave the others off. The test listens for up to 30 seconds without replying to probes. The controller cannot finish connecting until the service resumes. The script restarts the service on exit if the same receiver is still present.

Move a stick after restart. The listener reports whether it matched a request. The script allows 30 seconds for the restarted service to find a controller during its channel scan, then 15 seconds from the first association for encrypted input. A retry cannot extend that second deadline. A match followed by a failed reconnect makes the script fail.

The PC stays awake throughout. A match shows that the listener recognized a reconnect request. A timeout is inconclusive. Neither outcome tests USB signaling during sleep. See the [receiver tests](WIFI.md#receiver-tests).

### Fresh pairing without a dongle

The [automated tests](#running-the-tests) simulate an original Xbox One controller (`045e:02d1`, firmware 1.1.279.2) from an empty profile through authentication, encrypted input and a saved reconnect. Channel 36 covers an early directed power-on request followed by one sync, a successful monitor retry and an AP reply after two missing ACKs and temporary station setup. On channel 6 the simulated controller associates despite three negative delivery reports. These tests supply incoming frames in software. Only a hardware run can show whether a real controller receives a reply.

Use a controller that has never paired with the selected **receiver address**. An empty Xax profile alone cannot establish this. Pairing can replace the controller's previous wireless association. Keep other controllers off for the first run. Do not remove saved controllers or delete profiles to prepare this test.

1. Build with `cargo build --release --locked`. Unplug all Xbox receivers. Record `./target/release/xax wifi status`, your network and `./target/release/xax wifi probe INTERFACE`. Note the driver, permitted channels and eligibility for monitor and temporary station retries. If the card service is active, finish playing and stop that instance temporarily with `sudo systemctl stop "$(systemd-escape --template=xax-wifi@.service INTERFACE)"`.
2. Choose one of the following procedures. Use a disconnected card for a dedicated test. Keep another way to access the computer during shared tests.
   - **No populated profile.** Run `sudo ./target/release/xax wifi run INTERFACE --channel 36 --pair` if permitted. To compare bands after a failure, stop with Ctrl-C and try `--channel 6` if permitted. Add `--pause-nm` to pause scans on a disconnected, managed card with NetworkManager 1.58 or later. For a shared connection, replace the channel and pause options with `--share`.
   - **One populated profile.** Run `sudo ./target/release/xax wifi run INTERFACE --auto --share` to use that profile, or replace `--share` with `--dedicated` for an idle station. In another terminal run `./target/release/xax pair --wait --port wifi:INTERFACE`. This adds a successful pairing to the existing profile, including when it belongs to an unplugged receiver. Stop if there are multiple populated profiles.
3. Turn on the fresh controller and hold its pairing button until it flashes rapidly. If Xax prints `Controller address learned`, follow the [restart procedure](WIFI.md#pair-and-check-input) immediately. Move a stick. Record the channel, request signal, AP submission time, ACK or distinct failure reports, retry route and time to association. These are host timings. Compare the requested rate with the reported rate and retry count when available. A missing TX status is inconclusive. If available, use an independent receiver on the same channel to check whether the AP reply and monitor retry actually went on air.
4. Check `./target/release/xax status --port wifi:INTERFACE --watch`. Require authentication, encrypted input and a responding gamepad. Stop the foreground session and rerun the same command without `--pair`. Turn the controller on normally. Require fresh encrypted input again with pairing closed. Score first pairing and saved reconnect separately. If only a saved controller connects, fresh pairing remains unverified.
5. Stop with Ctrl-C. Restore the original network and restart a previously active instance with `sudo systemctl start "$(systemd-escape --template=xax-wifi@.service INTERFACE)"`. Check Wi-Fi and the saved devices. Redact addresses and identifiers before sharing logs.

### Reproduce the pairing timing checks

Run `bash tests/wifi-pair.sh --check` from the checkout for the software checks. For hardware trials, start with an active, idle Xax Wi-Fi service, a saved controller and all pads off. Unplug all receivers except for the USB comparisons below. Run one command at a time as your normal user. The script builds the checkout, uses sudo to stop the affected services, records a local log under `target/wifi-pair-*.log` and restarts the installed services on exit. **Sharing can interrupt Wi-Fi.** Keep independent access available.

| Command | What to measure |
| --- | --- |
| `bash tests/wifi-pair.sh INTERFACE --share` | Shared channel and empty profile at the usual address. Power the pad on normally at `READY`. At `Prepared a directed reply` or after five seconds, hold sync once. Record the first ACK, association and encrypted input separately. |
| `bash tests/wifi-pair.sh INTERFACE --new-address` | Fresh receiver address, no preloaded station entries, no dongle. Read the recovery warning first. |
| `bash tests/wifi-pair.sh INTERFACE --restore` | Pair the same controller back to the usual address using the card alone. Prepare temporary transmit entries for the saved addresses before opening pairing. |
| `bash tests/wifi-pair.sh INTERFACE 36` | Dedicated channel on a disconnected station. Substitute another permitted channel as needed. |
| `bash tests/wifi-pair.sh INTERFACE --monitor-first` | Shared channel, request 6 Mb/s via the monitor for the first reply if available, then use the AP. Test builds only. |
| `bash tests/wifi-pair.sh INTERFACE --silent` | Advertise pairing but withhold all Xax replies. Watch for the selected pad's association for up to 30 seconds after its first pairing request. No controller is admitted. |

At `READY` turn on one saved controller normally. Follow the timing prompt, then hold sync until it flashes rapidly. For a one-press measurement, record a restart prompt as a miss. For the recovery path, if Xax prints `Controller address learned`, **immediately power-cycle the pad and hold sync again within the same window**. Briefly removing and reinserting a battery worked on the original Xbox One pad. Move a stick. The enrollment tests restrict the trial to saved controller addresses and authenticate from an empty temporary profile. They compare the resulting credential with the original, reload the temporary record and check the saved profile. Score the controller result and Wi-Fi cleanup separately. Check `xax wifi status` and your network after service restart.

**Recovery warning for `--new-address`, `--observe` and `--prepared`.** The controller can remember the new receiver even if the test stops before input. Once the services restart, turn it off, disconnect any USB receiver and try powering it on normally. If it cannot reconnect, turn it off, run `bash tests/wifi-pair.sh INTERFACE --restore` and sync at `READY`. Check ordinary power-on with pairing closed afterwards. Recovery may need another attempt. If the card does not support temporary stations, pair back using the original dongle's button and the pad's sync button. Keep the saved Xax records.

Each fresh-address trial chooses a random Xbox address distinct from the card's usual receiver address and all Xax profiles. Only the temporary Xbox AP uses it. The station MAC stays unchanged. The original address remains reserved and silent. After the first accepted pairing request a separate receive socket watches for the same pad requesting association at the old address. Such a request can confirm an attempted fallback but can never enroll the pad. The radio may filter it before delivery, so silence on this socket is inconclusive. A pass requires encrypted input at the new address and a matching credential in the temporary profile.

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

The management observer filters management, ACK, RTS and CTS frames for the trial addresses and saved controllers. The kernel passes at most 64 frame bytes after the radiotap header. In `--timing`, the USB radio can automatically acknowledge its own address. Compare with the unanswered address and check the card’s reported ACK status. Neither destination simulates the controller’s receive window.

Both QoS trials use a separate filter restricted to short, unprotected frames from the temporary AP to the USB radio. Each observed closed beacon permits one submission. The requested settings are 6 Mb/s for setup and HT20 MCS 6 with a long guard interval for play. With `controller_uapsd`, the test creates a station for the USB observer and the driver selects both rates. `--qos` sends three frames per class, up to 12 in eight seconds. `--qos-long` allows up to 400 in 65 seconds. The limits cover the measurement loop. Allow extra time for service and interface setup and cleanup.

Each submission has a 60 ms observation window. Only matching first transmissions count toward the observed rate histogram and USB timing. The rate comes from the observer's radiotap data and appears as unknown when missing, conflicting or unsupported. Possible changes to sequence, traffic ID or other QoS bits are counted once per field per window. An earlier empty frame arriving late can also produce a sequence difference. The observer keeps waiting for an exact match.

Both times start at the host send call. USB observation includes receiver and host delays. Compare the number of matches with the number sent before interpreting percentiles. A missing frame class makes the trial inconclusive. Neither trial verifies encrypted delivery, controller response or on-air latency.

For enrollment comparisons the observer logs timing, rate, signal, sequence, retries and whether the reply payload matches. No frame bodies or addresses are saved. `Air` times are host observations, including USB batching. Prefer differences between nearby receiver TSFT readings when available. A radio ACK only identifies its destination. The counter includes only ACKs to the AP observed immediately after a matching reply within 1 ms. This correlation alone cannot prove delivery. A monitor can miss frames, especially short ACKs.

### Killer AX1650s shared mode

On Fedora 45 with Linux `7.3.9-300.fc45.x86_64`, a Killer Wi-Fi 6 AX1650s (PCI `8086:43f0`, `iwlwifi`) shared channel 161 with two original Xbox One controllers (`045e:02d1`, firmware 1.1.279.2). The saved controller originally associated and sent Hello, then timed out waiting for metadata. Changing command priority or spacing empty replies alone did not restore delivery.

With AP-side U-APSD and a fixed setup rate, the pad still failed to acknowledge Identify. On the same conventional AP with driver-selected rates it acknowledged Identify, authenticated and delivered encrypted input. The release build retained the normal P2P-GO sharing policy. The first pad reconnected. The second acknowledged the first pairing reply and associated 2.560 seconds after submission. Both completed encrypted setup.

During simultaneous stick movement, one 10-second sample showed 121.5 and 121.6 input reports/s. Both slots showed zero reconnects. The two-minute session recorded zero monitor socket drops.

After installation the service reconnected both saved controllers with pairing closed. The shared channel rating went from stable at two minutes (long wake gaps in 2 of 54 measurement windows) to degraded at eight minutes (9 of 184 windows). Xax recorded zero link losses. This short test leaves long sessions, other channels and suspend unverified.

The [`Unhandled alg` warnings](WIFI.md#intel-unhandled-alg-warnings) carried two [Intel receive status values](https://codebrowser.dev/linux/linux/drivers/net/wireless/intel/iwlwifi/fw/api/rx.h.html#228). Both `0x3000707` and `0x4000707` have `SEC_UNKNOWN` and `SRC_STA_FOUND` set with `KEY_VALID` clear. The high bits identify firmware stations 3 and 4 in this run. After slot 2 reported itself inactive, only `0x3000707` appeared in the next minute.

With the AP active, [mac80211](https://codebrowser.dev/linux/linux/net/mac80211/iface.c.html#1435) can run the passive monitor without adding a monitor interface to the driver. The [Intel driver](https://codebrowser.dev/linux/linux/drivers/net/wireless/intel/iwlwifi/mvm/rxmq.c.html#507) still issues the warning and rate-limits messages. Warning counts cannot measure packet loss.

Two later guided pairing runs on channel 161 both reported two missed replies, then association and thousands of polls without Hello. In the second run, switching to host replies at 253 polls still resulted in a timeout. A fresh trial with host replies and driver-selected rates got a first-reply ACK, Hello about 0.52 seconds after association, 1,010 encrypted input reports and a successful reconnect. The controller was already saved. This run does not establish why the first replies were missed or verify first use with a new controller.

A third run launched from the tray started with host replies and driver-selected rates. The first request arrived without a preceding power-on hint. Both replies missed. The pad associated and sent 243 polls without Hello in about two seconds. Xax requested another sync. The reply through a temporary station received an ACK, association followed after 2.56 seconds and encrypted input arrived 5.74 seconds after the new request. Xax received 1,064 reports and the reconnect passed. This saved controller needed a second sync. The run did not test preparing a station at the first request.

To test earlier preparation, choose **2** and look for **First reply submitted via AP with temporary station** in the trial result. Follow the latest restart or sync instruction before the countdown ends. Submit the whole file even if the first attempt succeeds.

### Killer AX1650s dedicated mode

Two controllers connected to the Killer Wi-Fi 6 AX1650s in dedicated mode. With both connected, we unpaired one controller and paired it again. The other controller stayed connected throughout.

### Panda PAU0B dedicated mode

On Fedora 45 with kernel `7.3.9-300.fc45.x86_64`, Xax 0.5.1 from the working tree at `2d57dbd` used a Panda Wireless PAU0B (MediaTek MT7610U, USB `0e8d:7610`, `mt76x0u`). One saved Xbox One controller (`045e:02d1`, firmware 1.1.279.2) was expected to reconnect and deliver encrypted input. Ethernet stayed active, the MT7922 stayed offline and pairing stayed closed. The radio-only check passed on channels 36, 161 and 1.

The controller tests used `xax wifi run INTERFACE --channel N --saved --wifi-only`. The Panda was disconnected throughout. Check the station's administrative `UP` flag before starting Xax. Both conditions below showed `operstate=down`.

| Panda station at startup | Channel | Controller result |
| --- | --- | --- |
| Up | 36, 161, 1 | Repeated association and disassociation before Hello. A diagnostic build on 161 and 1 counted up to 14 repeat association requests per attempt and no accepted polls. |
| Down | 36 | First association succeeded. Xax delivered 2,218 reports, with zero reconnects at 63 seconds. Idle wake rate was about 124 Hz. |
| Down | 1 | The first security exchange timed out after 174 of 274 bytes were acknowledged. The second attempt timed out waiting for encrypted metadata. The third delivered 2,216 reports, with zero reconnects at 56 seconds. During stick movement, 1,281 reports in 10.35 seconds gave 123.8 reports/s. |

For the successful runs, we brought only the idle Panda station down before launching the release build. The [Linux driver](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76x02_util.c.html#303) can change the hardware address when it adds the first interface. This may explain the difference. The trials did not measure hardware acknowledgments or test sharing a live Wi-Fi connection.

### MT7922 pairing timing

Before the temporary station change, an original Xbox One controller (`045e:02d1`, firmware 1.1.279.2) already knew the receiver address. The MT7922 used `mt7921e` and a shared Wi-Fi Direct group owner on channel 161 with no USB receiver. Each row records one completed attempt. Times are from the first reply submission, or from the first request in the silent control. Input observations are sampled by the test loop.

| Trial | Next request | Association request | Encrypted input |
| --- | ---: | ---: | ---: |
| Empty temporary profile, AP first | Time unavailable | 20.377 s | Delivered |
| Real profile after removing the Xax entry, AP first | 16.235 s | 18.636 s | Delivered |
| Delay retry advertising by 3.2 s, AP first | 17.743 s | 20.173 s | 25.040 s |
| Monitor first | 16.865 s | 19.251 s | 23.497 s |
| Silent control, no Xax replies | 17.367 s | 19.763 s | No admission |

The four responding runs submitted the first reply in 20–208 µs and got three negative delivery reports each. The final report preceded association by 2.336–2.420 s. The five-second grace period preserved the invitation. Delaying the retry beacon and reversing the reply order produced no clear speedup. The delay variant was dropped. Earlier USB receiver logs showed association 1.74–2.87 s after the reply.

The silent control establishes that this pad could return on its own. Empty-profile enrollment and the successful real re-enrollment cannot prove that the pad accepted a pairing reply. After the real profile returned to two saved controllers, normal power-on with pairing closed delivered encrypted input 3.72 s after association and 243 reports without reconnecting.

On Fedora kernel 7.3.9, the same pad requested pairing at a new temporary address on channel 161 at −44 dBm. AP submission took 23 µs. Linux reported no ACK after 11 and 21 ms. The next request arrived after 16.940 s and the final failure after 16.954 s. The pad never associated at the new address. After service restart it associated with the original address within 0.82 s. One authentication retry later, encrypted input resumed without the dongle. Both saved records remained intact.

Treat `reported retries 0` cautiously. The [mt7921 transmit status path](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt7921/mac.c.html#474) calls [mt76 code that clears the rate index](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76_connac_mac.c.html#759). [mac80211 can then report zero retries](https://codebrowser.dev/linux/linux/net/mac80211/status.c.html#895) even when the actual number of radio attempts is unknown.

One earlier attempt in the real-profile session was interrupted by a station channel change. The first temporary trial and silent control timed out returning to 6 GHz after releasing the station settings. The supplicant reported expired scan entries. The [scan freshness check](WIFI.md#internet-on-the-same-radio) added afterwards passed the read-only check below. The new-address trial completed the return roam to 6 GHz.

```sh
XAX_TEST_WIFI=INTERFACE cargo test --offline --locked --bin xax -- --ignored linux_wifi_cached_scan
```

### MT7922 fresh enrollment

On Fedora 45 with Linux 7.3.9, Xax used the MT7922 on shared channel 161 and an original Xbox One controller (045e:02d1, firmware 1.1.279.2). The original Xbox USB receiver (045e:02e6) could also act as an independent observer. The measurements below come from separate runs.

| Measurement | Result |
| --- | --- |
| New receiver address, ordinary replies | The USB monitor heard the request, the card’s ACK to the pad, and 45 matching copies of three submitted replies at 6 Mb/s. No ACK to the AP or association followed. First reply observed 6.414 ms after the request. |
| Hold the beacon unchanged during submission | Host submission took 26 µs. The observer saw the reply 11.130 ms after the request. Still no ACK. This change was discarded. |
| USB dongle as receiver, card listening | Receiver timestamps showed a 278 µs request-to-reply interval and a further 61 µs to the ACK. Association took 2.560 s. |
| Card as receiver with the pad address prepared in advance, new AP address | USB monitor saw a matching reply after 276 µs and the ACK 61 µs later. Association took 2.560 s. Encrypted input arrived after 6.466 s. |
| **No dongle, new AP address, empty profile and no prepared addresses** | Linux accepted both submissions and reported two missing ACKs. Xax learned the address and prepared the temporary entry. After a battery restart and another sync, the next request arrived at 29.491 s. The ACK report came 3 ms later, association followed the request by 2.560 s and encrypted input arrived at 36.576 s overall. The original profile was unchanged. |

The timing comparison sent the same directed pairing response to the USB monitor. In each row the range covers three submissions. The computer’s AP used the same channel and identity throughout each comparison. Host times include USB and scheduling delay.

| AP role | Without an entry | Unrelated entry | After removal | Matching entry | Matching entry creation |
| --- | ---: | ---: | ---: | ---: | ---: |
| Wi-Fi Direct group owner | 5.671–7.056 ms | 5.435–6.387 ms | 5.275–6.554 ms | 281–290 µs | 24.902 ms |
| Conventional AP | 5.057–7.207 ms | 6.333–6.501 ms | 6.001–8.130 ms | 299–315 µs | 3.157 ms |

The faster result required both the matching entry and a listening receiver in later tests. The [Linux mt792x transmit path](https://github.com/torvalds/linux/blob/master/drivers/net/wireless/mediatek/mt76/mt792x_core.c#L158-L182) selects different transmit contexts for a known station and an unknown destination. Where the extra time is spent inside the radio remains unknown. Both submission paths, turning off ACK requests, sending a prior probe response and stopping the companion monitor still left multi-millisecond delays.

Registering the station synchronously on the first request cost 24.950 ms through submission. A later request got an ACK but the pad never associated. Pressing sync during an ongoing search also produced a late ACK without association. Retaining the entry through metadata discovery led to a timeout in one trial. A subsequent association after removal delivered encrypted input. These are individual observations. A restart and a fresh sync still matter, and several trials needed retries during setup.

**Recovery without USB.** The first `--restore` run received a late ACK without association. On the repeat the first reply was acknowledged, association took 2.560 s and encrypted input arrived after 6.375 s with one encryption retry. Both saved records and the original station and Xbox AP addresses were intact. The installed Wi-Fi service then reconnected the controller and delivered encrypted input with pairing closed and the dongle unplugged.

### MT7922 one-press enrollment

On shared channel 161, the same original Xbox One pad still remembered the original receiver address. Two `--share` trials used an empty temporary Xax profile, no preloaded station entries and no USB receiver. The card heard the pad’s directed association request at power-on before the user pressed sync. It used the address only to prepare the private AP. Both runs submitted the first directed reply in 21 µs. Linux reported an ACK after 2 ms. This measures the time until Xax received feedback. These two runs had no independent radio measuring transmission time.

| Trial | Association after first reply | First encrypted input | Automatic recovery |
| --- | ---: | ---: | --- |
| One sync, movement requested | 2.560 s | 13.023 s | Encryption confirmation timed out, then the pad reconnected |
| One sync, rest requested | 2.560 s | 13.168 s | An invalid authentication acknowledgment ended the first exchange. A fresh exchange succeeded |
| Original USB reference | 2.560 s | 5.833 s | None |

Both runs preserved the saved records. After the second test, normal power-on with the installed Wi-Fi service and pairing closed delivered encrypted input. This measures one-press enrollment at a **remembered** receiver. For a receiver the pad has never seen, use the separate `--new-address` trial.

**New-address experiments.** The observer saw no earlier request before the first sync on the new address. Creating the entry in the initial, unassociated station state on a conventional AP took about 2 ms through submission. First replies appeared after 7.345 and 8.848 ms. Neither resulted in association. A late ACK more than 16 seconds later did not lead to enrollment.

- Dedicated channels 161 and 6 both showed about 5.2 ms to the USB address without a station entry and about 0.3 ms with one. A reserved address with no listener still took about 5.2 ms with a matching entry. Slow samples often included a CTS addressed to the AP. Changing the RTS threshold and CTS protection did not eliminate the delay. The original threshold was restored.
- A separate discovery AP heard the first request. The card prepared the new AP in 185 ms. The observer confirmed the new beacon, but no request reached it in 25 seconds. A separate 23-second passive check on channel 1 saw no early probe from this pad.
- One broadcast pairing reply was visible 176 µs after the request. The controller never associated. The driver continues to use directed replies.

### Test controller wake on a computer card

Use the current installed build, including its `xax-sleep.service` and udev rules. The hook must wait for the computer-card lock. A binary from a checkout paired with an older installed sleep hook can miss the preparation window. Start with one saved Xax profile and one controller that already delivers input on the card. Save work and keep a physical wake button and independent network connection available. The test never suspends the machine itself.

1. Unplug Xbox receivers. Note the current `xax wifi status`, network and wake settings. Run `xax wifi probe INTERFACE --dedicated` and record the driver, channel choices, WoWLAN and hardware wake state. If the service is active, stop its instance temporarily with `sudo systemctl stop "$(systemd-escape --template=xax-wifi@.service INTERFACE)"`. Leave the card disconnected for the dedicated test.
2. Run `sudo xax wifi test-wake INTERFACE --dedicated`. Use `--channel N` to repeat a specific permitted channel. Add `--pause-nm` to pause scans on a disconnected NetworkManager-managed station with version 1.58 or later. The test selects the automatic profile read-only and leaves pairing closed.
3. Within 90 seconds, turn on the controller and move a stick. After Xax confirms encrypted input, suspend manually within 90 seconds. Confirm the controller switches off. If it stays on or the machine wakes immediately, record that separately.
4. After at least five seconds asleep, turn on the same controller. If the PC stays asleep for 15 seconds, wake it manually. Move a stick after resume. Xax waits up to 45 seconds for fresh encrypted input from that controller on the retained AP.
5. Record the selected sleep mode, approximate time asleep, device wake event counts, IRQ comparison, AP status, whether manual wake was needed and whether encrypted input returned. Compare the probe with step 1. Restore the original network and restart the previously active service with `sudo systemctl start "$(systemd-escape --template=xax-wifi@.service INTERFACE)"`.

**Score wake and reconnect separately.** A zero exit status means Xax observed one successful suspend, restored its policy and saw the same controller deliver fresh input. Manual resume can produce all three. An upstream bridge IRQ may represent many devices. A missing IRQ or wake counter is inconclusive. Report a controller wake only if the PC remained asleep until the button press and woke without another action. Repeat with the controller left off as a negative control, then wake manually and turn on the controller. An independent receiver is needed to check over-the-air beacon continuity.

For shared testing, keep Wi-Fi connected and use `--share` on both the probe and test commands in place of dedicated options. Skip this if the probe selects P2P-GO, a temporary roam or an unavailable wake path. Check station connectivity and power saving after resume. Repeat a successful trial with `sudo xax wifi run INTERFACE --auto --share --wake` to exercise normal rediscovery and gamepad handoff.

The default Rust suite exercises capability combinations, policy conflicts, lost replies, interruption, marker cancellation, repeat suspend barriers, wake evidence and encrypted reconnect with a new key. These are simulations. The following commands run the focused checks without changing a radio or suspending the host.

```sh
cargo test --locked --bin xax session::wifi::interface:: session::wifi::hardware::
cargo test --locked --bin xax session::wifi::tests::shutdown::wake_test
bash tests/wake-listener.sh --check
```

### Computer Wi-Fi wake experiments

Run the scripts as your normal user. They build locally and use sudo for the selected test. Substitute the computer's Wi-Fi interface for `INTERFACE`. Unplug Xbox receivers, close pairing and switch off the controllers.

With Xax Wi-Fi already running, check what a saved controller sends while the PC is awake.

```sh
bash tests/wake-listener.sh --wifi-observe INTERFACE
```

Turn on one saved controller at the prompt. The test listens on a second filtered socket for up to 30 seconds. Xax handles the connection normally. Only directed requests to this Xbox AP are counted. The USB wake decision is simulated.

**Manual suspend tests on a dedicated MT7922.** Save work, keep a physical wake control handy and use an independent network connection. Wi-Fi may stall. Stop Xax Wi-Fi and disconnect only the selected station first. These tests require an idle NetworkManager-managed card with WoWLAN and PCI wake disabled. Choose one test per sleep cycle.

```sh
bash tests/wake-listener.sh --wifi-sleep INTERFACE
bash tests/wake-listener.sh --wifi-pattern INTERFACE
```

Both tests create a closed Xbox AP and temporarily pause management of the idle station. The first uses magic-packet wake as a control. The second checks for a firmware-specific exception to the normal Ethernet pattern format. While still awake, turn on one saved controller at the prompt. When its association matches, turn it off. The test programs a pattern for that request's subtype, receiver address, controller address and BSSID. It ignores the retry flags and duration.

At the suspend prompt, manually suspend within 90 seconds. After five seconds asleep, power on the same controller. If the PC stays asleep for 15 seconds, wake it manually. If the light went out, turn the controller back on immediately. The listener never answers requests. It checks the AP and listens on a new socket after resume. Report whether manual wake was required, even if the test passes.

The tests restore the temporary wake settings on exit and release the station. Reconnect Wi-Fi and restart Xax Wi-Fi if previously running. A match after resume only confirms reception while awake. Neither the wake counters nor an unchanged AP interface prove continuous beacon transmission during sleep.

### Radio handoff

**Requires an unplug.** Use a [supported original or slim adapter](WIFI.md#wireless-wake). Record the port and last working channel from `xax status`. Leave the adapter connected to the running service on `mt76x2u`, switch off the controllers and close pairing. Run as your normal user.

```sh
bash tests/wake-listener.sh --handoff PORT CHANNEL
```

The test stops the idle port's service, starts an Xbox AP with closed pairing through Linux and verifies the beacon in hardware. It then detaches that one USB interface and checks whether the same beacon, clock and transmit counter remain active for 350 ms. It requests that MAC transmission and reception stop even if measurement fails. The test never loads firmware. A stalled device might continue transmitting beacons until unplugged.

Unplug the adapter when prompted, or if the test stalls for more than five seconds after announcing detachment. Plug it back in for normal use. If the test stops before detachment, the script restarts the service on the same device. A positive result shows that the dongle counted beacons after driver removal. It does not establish over-the-air reception, firmware replacement or suspend operation.

For a separate check of the firmware reset, use the same setup and unplug instructions.

```sh
bash tests/wake-listener.sh --handoff-reset PORT CHANNEL
```

This repeats the handoff check. Only after disabling transmission and reception, confirming both are idle and checking the same closed beacon does the test send one vendor reset. It checks the firmware ready flag, radio clock and beacon memory again. A ready flag that stays set makes the result inconclusive. No firmware is uploaded, and the test never requests that transmission resume. An unresponsive receiver requires an unplug.

To check the return path with only the stock driver, use the same initial conditions and run

```sh
bash tests/wake-listener.sh --handoff-rebind PORT CHANNEL
```

After the reset check, Xax releases its claim and asks Linux to reprobe that USB interface. The test verifies that `mt76x2u` recreated the wireless interface on the original USB device. **Unplug and reconnect if prompted, if detachment stalls for five seconds, or if the reprobe stalls for ten seconds.** Otherwise leave the adapter connected. Turn on one saved controller at the service restart prompt and move a stick. A pass requires encrypted input without a replug.

### NDS32 cross-build

The host driver and upload logic run in Rust. The receiver runs a freestanding C program with NDS32 startup and register access in assembly. Rust’s standard compiler does not target this processor. The USB and receive simulations compile the same C sources against simulated registers.

Firmware developers can run an offline link check with a local little-endian NDS32 GCC and binutils. The tested [kernel.org cross-toolchain](https://www.kernel.org/pub/tools/crosstool/) is `nds32le-linux` GCC 12.2.0. With its executables on `PATH`, run the following command. To use a different location, set `CROSS_COMPILE` to the full path prefix ending in `nds32le-linux-`.

```sh
bash firmware/wake/build.sh
```

The script checks the ELF target, entry point, memory limits, unresolved symbols and relocations. It writes the ELF, instructions, constants, disassembly and stack usage to `target/wake/nds32/`. It downloads nothing and never opens a USB device. Run `bash tests/wake-listener.sh --ram-check` to rebuild, run the C self-test on the host and check the upload using a simulated receiver. This also runs the regular offline checks and compares the linked receive instructions and constants with the files in `firmware/wake/mt76x2/`. The comparison uses the toolchain and flags above. The live reception tests keep their 15-second limit. The installed service listens continuously while asleep.

Both models use the same linked instructions. The slim loader transfers the first 64 bytes (the reset vectors) last. On the MT7612 revision Xax skips the ROM patch semaphore, matching the [Linux loader](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76x2/usb_mcu.c.html#59). The offline tests check per-model USB descriptors, transfer order and the return path. They cannot establish that a physical adapter wakes the host.

To regenerate the embedded image after a reviewed source change, run `bash firmware/wake/build.sh --rx` with the same toolchain. The two files to review and copy from `target/wake/nds32/rx/` to `firmware/wake/mt76x2/` are `ram.text` and `ram.constants`. Rerun `bash tests/wake-listener.sh --ram-check` to verify the copy. Normal builds use the embedded files directly.

### Radio handoff to RAM

**Start plugged in, with the installed service online and both pairing and controllers off.** This optional check combines the [radio handoff](#radio-handoff) and [cross-build](#nds32-cross-build) on the selected receiver. It interrupts the service and requires a physical unplug. With the toolchain available, run as your normal user.

```sh
bash tests/wake-listener.sh --handoff-ram PORT CHANNEL
```

Only after the reset check passes does Xax transfer its test program into volatile memory. The input contains the public closed beacon, a synthetic peer and a synthetic packet. The program compares the idle MAC, beacon controls and all 84 bytes of slot zero against the captured state. It reports the result and two clocks through a fixed USB request. The host requires two distinct tagged replies and checks that the radio clock advances with the USB frame counter. The program does not enable the radio or arm USB wake.

Unplug at the prompt or if the test stalls for five seconds after announcing detachment. Reconnect for normal use. Neither a successful upload nor a blinking light alone counts as a pass.

### Return from RAM

**Experimental.** Start in the same state as the [RAM handoff](#radio-handoff-to-ram). With the cross-compiler available, run as your normal user.

```sh
bash tests/wake-listener.sh --handoff-return PORT CHANNEL
```

This mode omits saved controller addresses and cannot start radio reception or issue a USB wake signal. Xax checks the boot controls, idle MAC, closed beacon and clocks. The RAM program serves only the original receiver’s cached USB descriptors through the Linux reset and returns to the stock loader when Linux restores the configuration. A descriptor mismatch stops the test before reattachment. Success requires the same USB device and encrypted controller input after the service restarts.

**Unplug the dongle for five seconds and reconnect it if prompted, if it stalls for five seconds after detachment, or if the Linux reprobe takes more than ten seconds.** On a successful return, leave it plugged in. Turn on one saved controller after the service restarts and move a stick.

### Live controller reception in RAM

**Experimental. The dongle can keep beaconing until unplugged if the program stalls.** Start with the selected adapter online, all controllers off and pairing closed. Keep the adapter within reach. With the [cross-toolchain](#nds32-cross-build) available, first run the offline check, then run the live test as your normal user.

```sh
bash tests/wake-listener.sh --ram-check
bash tests/wake-listener.sh --handoff-rx PORT CHANNEL
```

This starts the same Linux AP and performs the [RAM handoff](#radio-handoff-to-ram) checks. The separate receive image gets the closed beacon and up to 16 saved addresses. No pairing keys are transferred. The host compares the band, power controls and receive filter across the reset and upload. Only after both clock checks pass does it ask the dongle to resume its closed beacon and listen for up to 15 seconds.

At the listening prompt, turn on one saved controller normally. Leave both pairing buttons alone. The dongle listens for an association request without completing a connection. A match stops the test. A timeout, communication error or missing stop confirmation fails the check. The host reports aggregate counts and the last descriptor length. The PC and USB port remain awake.

On timeout the test also reports frame types, damaged or fragmented frames, probes, association requests, and how many headers matched a saved sender or the receiver. Each of these counts stops at 255. Categories can overlap. The separate MAC counters cover CRC and PHY errors, duplicates and overflows. No packet bytes or addresses appear in this report.

**Unplug at the prompt, after a five-second stall before listening, or after 20 seconds of listening without a result.** Reconnect the dongle for normal use. Check `xax status` after the installed service restarts. This test does not arm USB wake or change system power settings.

### Original adapter RAM test

**Experimental, interrupts controller service and requires a physical unplug.** The test is limited to an original `045e:02e6` with ASIC revision `76320044`. It runs a small standalone program from volatile memory. The program leaves the radio in reset and supports only a fixed USB status report. The normal service never loads it. Do not install its files as system firmware.

With the same toolchain available, note the physical port from `xax probe`. Switch off the controllers and unplug the adapter. Run as your normal user with the port substituted below.

```sh
bash tests/wake-listener.sh --ram-test PORT
```

The script runs the offline checks and uses sudo for the hardware step. It temporarily suppresses automatic startup for the selected port and original model, and removes the unused `mt76x2u` module. It stops if another device is using that driver. Connect the original adapter on the same port when prompted.

The host checks the chip revision, cold boot status, inactive radio and USB controller layout before transferring instructions and synthetic input. A successful upload alone does not prove execution. The receiver blinks and responds to status requests only after passing the listener self-test. The host requests two reports with distinct tags and checks that the USB frame counter advances. A button press turns the light solid without opening pairing. No button press is required.

Unplug when prompted. Wait for the script to restore normal driver loading before reconnecting the adapter. The PC stays awake throughout.

### USB port suspend and button wake

This uses the same unplugged original adapter, toolchain and temporary driver isolation as the [RAM test](#original-adapter-ram-test). The PC stays awake. This mode adds device status, remote wake permission and a single button-triggered resume signal to the test program. It temporarily allows autosuspend on this dongle. It leaves `power/wakeup`, hub settings and the computer’s Wi-Fi alone.

```sh
bash tests/wake-listener.sh --usb-test PORT
```

Leave the button released for the first cycle. Linux suspends the port and the test wakes it from the host. The receiver must report both transitions and zero pulses. On the second cycle, press and release the dongle button once when prompted. The test checks for an independent return to `active` before sending any more USB requests. The receiver must report two suspends, two post-suspend status checks from Linux and exactly one pulse. The receiver can see just one resume interrupt when it initiates the second wake itself. A timeout fails even if host cleanup wakes the device. Unplug at the prompt and wait for restoration, including after a failure.

During the second suspend, the physical button supplies a synthetic MT76 receive descriptor to the listener. The listener must match the saved sender and closed beacon and confirm that USB is still idle and authorized before allowing the signal. A pass establishes port wake only. Testing a saved controller and waking a sleeping PC require a running radio and separate checks.

### USB port wake from a saved controller

**Experimental.** This interrupts the receiver. The PC stays awake. Radio current during USB suspend has not been measured and may exceed the [USB suspend budget](https://compliance.usb.org/index.asp?UpdateFile=Electrical). Keep the adapter within reach. A stalled receiver could keep beaconing until unplugged.

Use the [live reception setup](#live-controller-reception-in-ram) with the adapter online, controllers off and pairing closed. Run as your normal user.

```sh
bash tests/wake-listener.sh --handoff-wake PORT CHANNEL
```

The test checks the same closed beacon and clocks before temporarily allowing autosuspend on this dongle. It leaves the autosuspend delay, system wake policy, hubs and computer Wi-Fi alone. Only USB suspend starts the radio. **At “USB suspended” turn on one saved controller normally.** It will flash without connecting. The receiver listens for up to 15 seconds. It must stop the MAC and receive queue on a match before issuing one pulse. Linux must report the port active before the test sends any more USB requests. A host timeout cannot count as a wake.

Leave the controller on. The test checks that Linux reclaimed the same adapter and that encrypted input returned after the service restarted. **Unplug for five seconds and reconnect if prompted, if detachment stalls for five seconds before the USB wait, if listening exceeds 20 seconds or if driver reclaim takes over ten seconds.** The PC stays awake throughout.

### One system sleep cycle

**Experimental.** Save your work and keep a normal PC wake control available. This test interrupts the receiver and networking during sleep. See the [standby power considerations](WIFI.md#wireless-wake). Use the same starting conditions and cross-compiler as the port test. The installed Xax sleep unit must be active in the sleep transaction.

```sh
bash tests/wake-listener.sh --handoff-sleep PORT CHANNEL
```

At the prompt, suspend the PC within 60 seconds. The script never requests system sleep. The receiver waits silently for Linux to authorize and suspend USB. Once the PC is fully asleep, turn on one saved controller immediately. If the PC stays asleep for 15 seconds, wake it normally. Leave the controller on, unlock and move a stick.

The test temporarily enables only the selected receiver’s USB wake setting, then restores it on return. It checks for one completed system suspend, a saved association, a single wake pulse, Linux’s post-suspend status check, the original USB device and encrypted input. Record whether you needed another wake control. A pulse alone cannot identify what woke the PC. Unplug the receiver for five seconds and reconnect if prompted or if driver reclaim stalls for ten seconds.

### Physical warm restart

Pair one controller with this version of Xax under the test account. Stop the driver, leave the adapter plugged in and wake the controller. The test needs exclusive USB access and access to `/dev/uinput`. Replace `PORT` with the port from `xax probe`.

```sh
XAX_TEST_PORT=PORT cargo test --release --locked --test warm_restart -- --ignored --nocapture
```

Move a stick during each of the five restart cycles. Each cycle passes when the stock wireless session starts, encrypted input returns and the adapter keeps its USB device number. To exercise a direct USB installation, set `XAX_TEST_FIRMWARE` to a verified local image. That test additionally requires a firmware warm reset and rejects cold uploads.

### Controller authentication

Run `cargo test --locked --bin xax -- trust:: attestation:: security:: session::approval first_use bonds::` to check the [issuer pins and first-use rules](src/trust/README.md), credential validation, encrypted handshakes and approvals. The simulated GIP v1 peer with an unknown issuer omits both usage extensions. Its GIP v2 counterpart uses issuer ID zero and no boot components. Tests also cover certificate expiration, altered boot digests, invalid signatures, failed proofs, key changes, rejected and expired requests, replayed input and Chatpad revocation. The simulated Chatpad writes to an in-memory test socket.

Run `cargo test --locked linux_status -- --ignored` on a host with Linux Unix sockets to check live pairing progress.

Run `cargo test --locked --test notifications -- --ignored` as a regular user with `dbus-daemon` and an action-capable `/usr/bin/notify-send`. The [Rust notification test](tests/notifications.rs) uses a private session bus and simulated devices. It checks the **Uncertified device** warning, dismissal, denial, approval and separate Chatpad consent without displaying notifications on your desktop.

For a hardware check, run `xax pair --wait` with a controller from an unknown issuer. Confirm that the request appears only after encrypted discovery and no input device appears before approval. Deny it, pair again and approve. Reconnect without pairing and check that input resumes without another prompt. Attach a Chatpad, deny keyboard access and verify the gamepad still works. Enable and revoke keyboard input with `xax chatpad SLOT on` and `xax chatpad SLOT off`. Unpair and check that the next enrollment asks again.

To verify an actual GIP v1 controller certificate, set `XAX_TEST_GIP_CERT` to the DER payload of the controller's certificate message and run `cargo test --locked production_accessory_credential -- --ignored`. Keep recordings and individual device credentials outside the source tree.

### Windows capture tests

Set the variable for the recording to its uncompressed PCAPNG path. Run `cargo test --release --locked FILTER -- --ignored` using the matching filter.

| Recording | Variable | Filter |
| --- | --- | --- |
| Original adapter and Xbox One S (Der-Eddy) | `XAX_TEST_GIP_ONE_S_CAPTURE` | `one_s_v2_capture` |
| Slim adapter and Elite Series 2 (WernerAUT) | `XAX_TEST_GIP_V2_CAPTURE` | `production_v2_attestation_capture` |

## Recording a result

For a computer card or Xbox receiver, attach the report from [guided diagnostics](#guided-wi-fi-diagnostics). Include the behavior you expected and anything you observed that the test could not measure.

Include the Xax version or commit, kernel version, adapter model, controller models and firmware versions if available. Note how many controllers were connected, what you did, what you expected and what happened. For intermittent failures, include how often they occurred and the matching lines from `journalctl -b -u 'xax@*.service'`.
