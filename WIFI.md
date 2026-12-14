# Xbox Wireless over Linux Wi-Fi

The stock Linux wireless backend runs on the original and slim Xbox Wireless Adapters. Normal installation and `xax run` use only the receiver attached to the selected USB port. Computer Wi-Fi is optional and disabled by default.

## Receiver isolation

The receiver uses its own USB radio, even if the computer has an active Wi-Fi connection. Install the [udev rules](packaging/80-xax.rules) before plugging it in. NetworkManager combines the radio switches of Wi-Fi devices, including unmanaged interfaces. On Fedora, restoring a saved software block on the Xbox receiver disconnected the computer’s Wi-Fi. The rules now mark only the supported Xbox receivers’ WLAN switches as `xbox-wireless` in udev. Kernel rfkill state, hardware blocks and airplane mode still apply.

The dongle service never calls `nmcli`, changes a radio block or borrows the computer’s card. If a receiver is software blocked, `xax status` and `xax probe` show the unblock command for that USB radio. Use its current numeric ID. Replugging can change it. A running service resumes automatically when the block clears.

The USB device keeps its systemd tag through driver binding so that the device unit stays active until unplug. On external receivers, a separate thread reads the pairing switch and updates the light on changes. The input loop never waits for an LED transfer. The receiver generates the blink pattern in hardware.

Integrated models `045e:02f9` and `045e:091e` may lack a static `mt76x2u` driver match. When one is unbound, Xax checks the USB interface, endpoints and chip revision. It then adds a temporary Linux USB match for that product and interface class and removes it after probing. Linux matches by model, so Xax refuses to add a match when two receivers of that model are present. It leaves existing drivers and matches in place. Integrated boards use `xax pair` and skip the external dongle’s button and indicator commands. This path needs physical testing.

## Receiver startup

On some kernels a warm reboot can leave an MT7632 receiver unbound with `could not get hardware semaphore for ROM PATCH` in the kernel log. On startup, Xax checks the original or slim adapter’s USB identity, chip revision, firmware state and idle radio under an exclusive claim. If the patch is ready and the lock is stuck, Xax releases it and asks Linux to probe that interface once. Xax leaves bound drivers alone. An unsuccessful retry requires a replug.

Each receiver saves its channel separately from its pairings after the first encrypted gamepad report reaches Linux. A permitted channel from suspend takes priority over the saved channel. With paired controllers, the receiver stays on that resume or saved channel for the first 15 seconds so you have time to turn on a controller after startup. If neither channel is available, it tries its usual starting channel for five seconds.

If no controller has connected, the receiver then checks both bands. It listens for one second per empty channel and at least two seconds after answering a saved controller’s probe. The startup scan keeps pairing closed and ends on successful input or one minute after startup. Computer Wi-Fi stays on its selected channel.

When you start pairing by command or button, an idle receiver returns to its preferred channel for the first 15 seconds. It then listens for two seconds per channel after each new beacon is ready. Changing channels takes time on the Linux driver. The pairing window still closes after one minute and the receiver stays on its current channel while a controller is connected.

## Automatic channel optimization

On a receiver with multiple permitted channels, Xax can change the starting channel of a reconnect scan after the last controller loses its link. The controller must have delivered encrypted input. Optimization never interrupts play, setup, a pairing scan or verification. Computer cards, shared connections and trigger tests do not use automatic optimization.

Two link losses on the same channel within two minutes qualify. On Linux Wi-Fi, a receive timeout also qualifies after two consecutive five-second windows with unusually long wake gaps. In each window, the longest gap must reach 50 ms and span at least five average wake intervals. A measured driver delay of 10 ms or more excludes that window. A low input rate or weak signal alone cannot trigger a change.

The receiver first tries a channel with recent smooth traffic for that controller, then considers unmeasured channels in its normal scan order. It excludes channels with a recent loss or a poor latest window from that first choice. If none qualify, Xax keeps the current channel. Automatic changes are at least 30 seconds apart.

The scan starts with pairing closed and stops on successful input. An empty scan returns to the receiver’s preferred channel after one minute. Direct USB uses its calibrated channel list. Only the Linux receiver saves a new preference to disk, after encrypted input arrives. No network scan or separate test traffic is required.

Use `xax status SLOT` to see the last automatic change and [connection health history](README.md#connection-health-history). The reported change is the first channel tried. Check **Channel** for the current one.

## Wireless wake

Xax enables continuous wake from suspend by default on compatible original and slim adapters with systemd. Connect it to a powered, wake-capable USB port and pair a controller first. The listener has no time limit. It cannot start a shut-down or hibernating PC.

| Adapter | Supported chip revisions | Wake verification |
| --- | --- | --- |
| Original (`045e:02e6`) | `76320044` | Physical suspend, wake and reconnect |
| Slim (`045e:02fe`) | `76320044`, `76120044` | Simulated upload and USB return. Physical testing pending |

Run `xax probe` to check the USB layout and driver. Xax verifies the chip revision before detaching the driver for sleep. An unknown layout or revision leaves Linux in control. The USB wake policy can be disabled while the PC is awake. Xax temporarily enables [USB remote wake](https://docs.kernel.org/driver-api/usb/power-management.html) on the adapter during suspend and restores the previous setting on resume. Driver WoWLAN support is separate. Xax leaves the USB hubs and the computer’s Wi-Fi settings alone.

Before suspend, Xax closes pairing, cancels unfinished invitations and [checks the receiver](src/radio/handoff.rs) for a closed beacon. Saved controllers stay paired. It loads a [listener](firmware/wake/listener.c) into the dongle’s RAM and keeps the existing channel and beacon. A reconnect request with a saved controller address and matching receiver address can trigger one [USB wake signal](firmware/wake/usb.c). After resume, Linux retakes the adapter and Xax authenticates the controller before accepting input. A wake request alone cannot unlock the desktop.

If wake setup stops before upload, Xax checks the reset, idle radio and USB link before returning the original loader to Linux. If the receiver’s return acknowledgment is lost after wake, Xax checks its original USB descriptors and serial number without repeating the command. If Xax cannot verify the device or the upload is incomplete, unplug and reconnect the receiver.

Continuous listening can increase standby power use. The adapter’s current draw has not been measured against the [USB suspend limit](https://compliance.usb.org/index.asp?UpdateFile=Electrical). To disable the listener, install with `./install.sh --no-native-wake`. Reinstall without the flag to re-enable it.

### Receiver tests

The original adapter woke a sleeping PC from a paired controller and resumed encrypted input without a replug. The [receive simulation](tests/wake-rx.c) covers three days of beacons and clock rollovers. Multi-day sleep on physical hardware remains unverified.

See the [listener tests](TEST.md#wireless-wake-listener), [USB wake test](TEST.md#usb-port-wake-from-a-saved-controller) and [system suspend test](TEST.md#one-system-sleep-cycle) for procedures. The timed tests use a short listening window. The installed service listens throughout suspend.

## Dongle priority

Run `xax wifi` to see the current setting and available commands. Use `sudo xax wifi on` to enable automatic switching across reboots. If several cards are available, specify one with `sudo xax wifi on INTERFACE`. The toggle excludes Xbox receivers. Check the selected card and its current state with `xax wifi status`. Run `sudo xax wifi off` to stop and disable it, including when the card is unplugged. Switching cards requires turning the service off first.

**This service is experimental.** It requires one nonempty saved receiver profile, AP and monitor support, and permission to start on channel 36. It waits while the selected station is connected or its radio is blocked. It never enables sharing, pauses NetworkManager, opens pairing or writes to the saved profile. Network scans can disrupt play. When the station connects, Xax releases its temporary interfaces. If setup fails, check `xax wifi status` for the service log command.

For one session, leave the service off and run `sudo xax wifi run INTERFACE --saved`. Replace the interface name with your own.

- Plugging in a supported dongle releases the computer card. With more than one dongle, Xax waits for the last to be unplugged before restarting the card. A startup failure on a plugged-in dongle leaves the card idle. The installed Wi-Fi service retries failures after three seconds, with a limit of five starts per minute.
- When the radio changes, Xax releases held controls and keeps each Linux gamepad open for up to 30 seconds from its original disconnect. The installed `xax-gamepads.service` holds the devices between radio sessions. A standalone foreground watcher does this while it runs. Input resumes after fresh authentication and protected device identification. Each controller keeps its own device even if players return in a different order.
- An expired timer, a different pairing or a change to the controller’s slot, identity, input layout or nickname requires a new gamepad. Uploaded rumble effects remain available on a reused device. Playback requested while disconnected is discarded.
- Add `--wifi-only` to the foreground command to ignore dongle arrivals. Omit `--saved` to use the card’s own pairing profile. For `--wifi-only --saved`, stop any other session using that profile first. A USB service with a different identity remains independent.
- A foreground session stops with Ctrl-C. The pairing option `--pair` opens a window once on the card. A later handoff never reopens it.
- To inspect the card, run `xax status --port wifi:INTERFACE`. Use `xax status` for USB receivers.

**Shared mode can interrupt Wi-Fi access even after Xax stops.** On one MT7922, both gamepads and the internet connection stopped receiving at the same time. Only use `--share` with an independent way to access the machine. See [shared radio testing](#internet-on-the-same-radio).

Both modes use the system's existing Linux wireless driver, a temporary AP for Xbox beacons and management replies, and a companion monitor for Xbox frames. Xax performs the controller protocol, CCMP and input processing in userspace. The optional computer card can operate without a USB adapter. Both modes use the distribution’s radio firmware. Linux still requires permission to administer the new interfaces, use a packet socket, and open `/dev/uinput`. The examples use sudo only for active operations.

## Hardware results

| Radio | Confirmed | Still open |
| --- | --- | --- |
| Xbox Wireless Adapter original, `045e:02e6` | Two controllers with encrypted input, re-pairing, rumble, battery reporting, pairing button, indicator light, wake from suspend and recovery from a reproduced ROM patch timeout. | Repeated host reboots, first pairing of a new controller, long sessions and suspend power use. |
| Xbox Wireless Adapter slim, `045e:02fe` | Linux driver support, recorded controller traffic and simulated USB transfers. | Physical pairing, input, button, LED and wake testing. |
| Integrated Xbox receivers, `045e:02f9` and `045e:091e` | Simulated USB layout, chip revision and driver-binding checks. | Both models need physical verification. |
| MediaTek MT7922, `mt7921e`, Fedora 45 | On channel 36, two original Xbox One controllers (`045e:02d1`, firmware 1.1.279.2) authenticated using a saved profile and delivered encrypted input to separate Linux gamepad devices with the USB receiver unplugged. | Startup sometimes required several attempts. Fresh pairing requests arrived on channels 36 and 6, but replies went unacknowledged. |
| Other manufacturers | Discovery uses Linux wireless capabilities without a vendor allowlist. Tests model the interface limits of Intel `iwlwifi` and Qualcomm Atheros `ath9k`. | Those tests cover the capability check only. Radio setup, controller traffic and latency require live tests. |

### Polling with two controllers

In a 12-second check of the release build, both sticks were moving continuously. Xax used channel 36 with `--pause-nm --saved`, Ethernet for internet and the USB adapter unplugged. Neither controller had a recorded startup failure or reconnect in that session.

| Controller | Input reports/s | Median wake gap | Worst observed p95 wake gap | Longest observed wake gap | Xax processing p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 119.5 | 8.06 ms | 10.91 ms | 16.58 ms | 23 µs |
| 2 | 120.1 | 8.07 ms | 10.97 ms | 16.53 ms | 25 µs |

Input rates use the change in delivered report counts over the entire sample. Wake gaps come from one status snapshot per second, each covering up to 256 recent intervals. The median and processing p95 are from the last snapshot. In a previous 12-second sample with the same options, the two pads delivered 86.8 and 77.8 reports/s with maximum observed gaps of 56.4 and 96.2 ms.

### Choosing the empty reply interval

On the MT7922, sending an empty QoS reply to every controller wake led to frequent gaps. Changing its priority and retry flags produced nearly identical results (84.4–84.9 Hz mean wake rate). In a second test both idle pads reached 117.9 Hz when Xax spaced the empty replies 30 ms apart. Returning to one reply per wake reduced their rates to 92.5 and 87.2 Hz.

A separate run compared three minimum intervals with both sticks moving on channel 36 and `--pause-nm` enabled. Each row covers four seconds. Input rates come from the Linux delivery counters, and the wake gaps use the radio's receive timestamps.

| Minimum interval between empty replies | Input Hz, pads 1 / 2 | 95th percentile wake gap | Longest wake gap | Acknowledged empty replies |
| --- | ---: | ---: | ---: | ---: |
| 30 ms | 114.5 / 116.2 | 11.9 / 11.2 ms | 24.5 / 18.3 ms | 118 of 118 / 117 of 118 |
| 62 ms | 119.0 / 119.0 | 10.6 / 10.4 ms | 16.6 / 16.3 ms | 60 of 60 / 61 of 61 |
| 94 ms | 118.7 / 119.5 | 9.1 / 9.1 ms | 16.4 / 16.8 ms | 38 of 40 / 37 of 40 |

Xax uses **62 ms** because it delivered similar input rates to 94 ms with fewer missed acknowledgments. This only limits optional empty replies after input is ready. Each controller has its own timer. Every fresh poll still updates link activity and can carry the next pending command. Xax processes incoming reports immediately. The radio still handles ordinary Wi-Fi acknowledgments.

These short samples cannot establish long-session stability, a sustained 125 Hz rate or a button-to-input latency advantage over Bluetooth or the USB adapter. The status field `driver_delay` measures from the Xax socket read to input delivery. Controller scanning, radio transit and kernel queues precede that measurement.

### Recovery and interference

A single-controller trace caught a reassociation request and a 4.22 s gap. Xax now answers directed probes on the encrypted link and replies to reassociation requests for existing peers. These management frames do not restart authentication, reset packet counters or extend the link timeout. A follow-up test confirmed a successful reassociation. Earlier tests on channel 165 also saw disconnects after one of two controllers was switched off. That scenario still needs retesting.

Before empty replies were spaced, a two-stick test on channel 36 overlapped a NetworkManager scan. It measured 65.2 and 66.7 input reports/s with wake gaps around 175 ms. When management of the disconnected station was paused, both controllers reached 88.7 and 93.5 reports/s during a later sample in the same session. Other stalls still occurred, so scans alone do not explain the issue.

### What the controller expects

On channel 36, a capture of the original adapter and the same controller showed a wake interval of about 8 ms. The adapter answered the controller's Hello with an empty QoS frame numbered 63. It sent Identify on the next poll, about 120 µs after that poll, using frame number 64 and payload `04 20 01 00`. The controller began returning metadata on the next wake. These timings describe one setup exchange. They do not measure button latency.

Xax queues commands separately for each controller and assigns one sequence across empty and data replies. A replay test checks the first 65 sequence numbers and the Identify payload. The computer card requests HT20 MCS 6 with a long guard interval. The receiver requests the 6 Mb/s basic rate during startup, then HT20 MCS 6 for play. The driver may choose a different rate. The time when Linux reports an acknowledgment does not establish when the frame went over the air.

The adapter used traffic ID 0. The successful MT7922 test used traffic ID 6 for commands, kept empty replies at 0 and bypassed software queueing on Xax's monitor socket. These changes were tested together. The managed station retains its normal queues.

If Linux is busy or the submission confirmation is lost, Xax waits for that controller to repeat its request. Other players can keep sending input. An unconfirmed reply does not use a pairing attempt or delay the idle channel scan. A radio going offline still triggers adapter recovery.

The queue holds up to 16 outgoing frames per controller. If it overflows, Xax retires only that connection. An unanswered Identify can use one extra wake window. A matching cleartext delivery acknowledgment or a primary metadata response cancels the queued retry. Battery and input reports leave the retry intact. Each protected copy gets a distinct CCMP packet number. Duplicate polls cannot advance the queue. Xax filters duplicate setup frames and processes input immediately after authentication and replay checks. A temporarily busy socket defers the pending command to the next poll while still delivering input.

Xax can acknowledge a metadata or authentication fragment in the same wake window, even if another message precedes it. A new Identify request replaces unsent copies from the previous request. After encryption, this includes the associated Pause and Start commands. A late first fragment cancels that sequence. If a transfer restarts while the transmit queue is busy, Xax drops obsolete partial acknowledgments and preserves completed acknowledgments for other messages.

If initial metadata times out or authentication fails, Xax asks only the affected saved controller to associate again. The service log reports byte counts for stalled transfers and the expected reply for a security timeout. An invalid security response ends that exchange. The controller must complete a fresh handshake and pass the usual credential checks. These diagnostics contain no packet contents or keys.

The original Xbox One controller (`045e:02d1`) acknowledges transport delivery separately from its security response. During a cold start on channel 11, one Hello response arrived 2.13 seconds after the first transport acknowledgment. Another exchange stalled after 743 of 825 certificate bytes. Xax keeps partial security messages until the existing four-second stage deadline and spaces the eight cumulative acknowledgment retries further apart if the offset stops advancing. Progress restores the normal 100 ms retry interval. The deadline stays fixed.

On `045e:02d1`, START enables gamepad reports before authentication. Moving a stick at power-on can use almost every wake window for input, delaying the security replies. Once the controller acknowledges START, Xax pauses reporting before sending the host Hello. A 14-byte primary report can still signal START if the active status was lost. Xax discards that report. The normal encrypted discovery sequence enables input only after credential and metadata verification.

Identical pending authentication messages share one queue entry. A valid transport acknowledgment can advance the sender and deliver the next fragment in the same window. A security response can also retire an obsolete retry before it consumes that window. An out-of-phase response leaves the sequence available for the expected reply.

On the original adapter (`045e:02e6`) on channel 11, one controller running firmware 1.1.279.2 took 3.17 seconds at rest and 18.41 seconds with continuous stick movement, including three security timeouts. With reporting paused during authentication, the first moving-stick trial took 5.07 seconds. After installation, two controllers tested in succession with stick movement took 3.18 and 3.21 seconds. All three patched runs succeeded on the first association. Each measurement runs from the first association to the first encrypted input report.

## Build and check the radio

From the Xax checkout, use the existing [build prerequisites](README.md#manual-dependency-installation). When NetworkManager is running, the optional computer-card mode uses `nmcli` to reserve the temporary AP. The USB service uses the dongle’s own radio. It scans permitted channels while idle and holds its channel for connected controllers. The following commands explicitly select a computer card.

```sh
cargo build --locked --release
./target/release/xax wifi probe INTERFACE
sudo ./target/release/xax wifi test-radio INTERFACE
```

Replace `INTERFACE` with your managed Wi-Fi interface. The read-only probe checks driver capabilities and permitted channels. The active test starts a temporary AP and monitor, transmits closed-pairing beacons for one second, checks the channel and AP address, then releases the interfaces. It does not pair a controller. Start with an idle radio and keep another way to access the machine during testing.

By default Xax asks NetworkManager to leave only its new AP unmanaged for the lifetime of that interface. It leaves the parent interface under its existing management. Xax does not edit saved networks, routing or the regulatory domain. The kernel owns the temporary interfaces through the creating socket and removes them when it closes. No DHCP server, bridging, internet sharing to controllers or ordinary Wi-Fi client admission is configured.

## Reconnect a controller already paired through Xax

If this computer has one saved Xax adapter profile, run the following with the Wi-Fi radio idle. Unplug the adapter to start the card.

```sh
sudo ./target/release/xax wifi run INTERFACE --saved
```

Power on a controller normally and move a stick. Wait for `first input report delivered` before turning on a second controller. Leave the pairing buttons alone. This mode presents the unplugged adapter's radio address on the temporary AP. It checks the existing device identity through the usual controller authentication process. The saved profile contains identity fingerprints and device preferences. Xax negotiates a fresh link key on each connection.

The profile is read-only. Pairing and changes to saved settings are disabled. A [Chatpad decision](README.md#uncertified-devices) for a user-approved controller applies only to this connection. Use the notification or the commands shown by `xax status --port wifi:INTERFACE`. To save a permanent choice, use the original adapter. Xax refuses to choose between multiple nonempty profiles, excludes this radio's native profile, and checks for USB receivers both at startup and during use. Plug the adapter back in to give it priority. A controller associated with the AP still needs to complete authentication, encryption and input delivery.

### Reduce background scans on an idle radio

If you use Ethernet or a second radio for internet, you can temporarily pause NetworkManager on the disconnected station. This prevents NetworkManager from scanning for or connecting to networks on that station during play. Xax checks that the station is disconnected and managed and requires both NetworkManager and `nmcli` 1.58 or later. The option is incompatible with `--share`.

```sh
sudo ./target/release/xax wifi run INTERFACE --pause-nm --saved
```

Use `--channel N` to select an allowed channel. Stop with Ctrl-C. Xax removes its runtime override when the session exits, including on SIGTERM, SIGHUP and setup errors. Look for `NetworkManager runtime override removed`. If Xax was killed with SIGKILL or reported a cleanup error, check the device name and state. If the same station is still unmanaged because of the test, clear the override with `sudo nmcli device set INTERFACE managed reset`.

## Pair and check input

Disconnect the Xbox dongle for this test. Pairing can replace a controller's previous wireless association. To go back, plug in the dongle and pair with it again.

```sh
sudo ./target/release/xax wifi run INTERFACE --pair
```

Hold one controller's pairing button until the light flashes rapidly. Move a stick. A pairing request or an acknowledged reply alone is insufficient. Look for association, encryption, verified metadata and the first input report. Check that the corresponding event device responds. Press Ctrl-C to stop the driver. Omit `--pair` on subsequent runs for an already bonded controller. The radio has a stable local Xbox address derived from its permanent MAC and uses a separate bond file per address.

In another terminal, use the same binary and specify its Wi-Fi port explicitly. Commands without a port continue to select USB adapters.

```sh
./target/release/xax status --port wifi:INTERFACE --watch
./target/release/xax status 1 --port wifi:INTERFACE --json
./target/release/xax pair --wait --port wifi:INTERFACE
./target/release/xax pair --stop --port wifi:INTERFACE
```

The normal controller authentication and bond checks still apply. If all three pairing replies have explicit delivery failures, Xax allows two seconds for a late association before reporting failure. Missing driver feedback alone does not trigger this timeout. If the controller never associates, the exchange stopped before authentication. Record the driver, kernel, channel, controller model, and last successful stage. Stop testing if the existing connection is affected. The optional computer card releases its temporary interfaces for suspend. Compatible original and slim dongles can run the [native wake listener](#wireless-wake).

## Internet on the same radio

Dedicated mode starts on channel 36 by default and refuses a connected station. Select another advertised channel with `--channel N`. Shared mode requires an existing connection and an advertised simultaneous station/AP/monitor combination. With a saved profile and the adapter unplugged, use the following commands while connected to a compatible network.

```sh
./target/release/xax wifi probe INTERFACE --share
sudo ./target/release/xax wifi test-radio INTERFACE --share
sudo ./target/release/xax wifi run INTERFACE --share --saved
```

The controller AP stays on the station's primary channel. Xax rejects 6 GHz, DFS, disabled channels, and frequencies where initiating a transmission is prohibited. It checks for channel changes and stops the controller session if the station leaves the selected channel. It never switches bands or disconnects the station to make sharing work. Firmware may refuse concurrency, affect roaming, or add jitter under load. A second radio or Ethernet can keep internet traffic separate.

### Observed sharing failures

The MT7922 (`mt7921e`, PCI `14c3:0616`, Fedora kernel `7.3.8-300.fc45.x86_64`) accepted a 20 MHz Xbox AP alongside the 80 MHz Wi-Fi station on channel 44. Both controllers authenticated and delivered input, then timed out 7 ms apart. The monitor receive counter froze. The station still reported an association but its receive count stayed at 3,322 packets while its transmit count rose from 291 to 349. Gateway and HTTPS checks failed after Xax exited. Toggling Wi-Fi did not restore scanning. Reattaching the card to the stock driver restored reception.

Follow-up tests used the same 5 GHz access point via a temporary NetworkManager profile, with station power saving on and Ethernet available for recovery. HTTPS requests were bound to the Wi-Fi interface.

| Workload | Wi-Fi result | Controller result |
| --- | --- | --- |
| 190 seconds of sharing | All 66 small requests succeeded. A separate attempted download transferred zero bytes. Eight scans lasted about 13 seconds each. | The second pad needed a retry. During 14 seconds of stick movement, input averaged 93.2 and 93.1 Hz. Longest observed wake gaps were 153 and 149 ms. |
| Download with the desktop's Wi-Fi settings closed | A 128 KiB download succeeded before Xax started. A 6 MiB transfer capped at 512 KiB/s stalled during play. The station froze at 4,796 received packets and HTTPS still failed after Xax exited. | Both pads reached encrypted input, then both stopped responding. No scan event was reported during the failure. |

These results demonstrate a shared receive stall. They do not establish which hardware, firmware or driver condition triggers it. A successful handshake, association status or short network request is insufficient evidence of stable sharing.

### Checking the link

The shared-mode guard samples receive counters once per second outside the input loop. After eight consecutive checks with no new station packets, monitor packets or beacons, Xax stops sharing if either condition holds.

- The station recorded at least three new transmit failures.
- The station sent at least three packets and either its previously advancing beacon counter froze or its last connected controller timed out during the same gap.

Outgoing traffic alone triggers a warning. New reception or a missing station sample clears the observation window. Xax leaves the card and network settings alone. Stopping the Xbox session cannot guarantee that a stalled Wi-Fi driver will recover.

Test the Wi-Fi route before starting Xax, during continuous stick movement, and again after stopping. For example, this explicit check sends a small HTTPS request through the Wi-Fi interface even when Ethernet is the default route. Xax itself never sends these requests.

```sh
curl -q -4 --interface 'if!INTERFACE' --max-time 5 --fail --silent --show-error \
    --output /dev/null --write-out 'Wi-Fi HTTP %{http_code} in %{time_total}s\n' \
    https://1.1.1.1/cdn-cgi/trace
```

Also check throughput and controller reports together under sustained load. A successful short request alone cannot establish that the connection is usable for gaming. If both controllers stop responding together, stop Xax and verify Wi-Fi connectivity before trying to reconnect them.

## Check polling and input rates

After first input, run either command in another terminal. The first shows both rates for every controller. The second adds wake intervals and driver delays for one slot.

```sh
./target/release/xax status --port wifi:INTERFACE --watch
./target/release/xax status 1 --port wifi:INTERFACE --watch
```

Circle one stick on each controller continuously for at least 12 seconds. Check the results while moving. The rates appear after one second and use up to about ten seconds of recent activity per controller. The JSON field `wireless.wifi_polling` includes the actual window length.

- **Wake Hz** counts observed QoS polls and accepted data frames. An input frame can take the place of a poll. The original controller's reference trace showed about 125 Hz, or one opportunity every 8 ms.
- **Input Hz** counts main input reports delivered to Linux. It can fall to zero when the controller is idle.
- **Wake gaps** show the median, 95th percentile and longest interval across the most recent 256 gaps between wake frames as seen at the packet socket. Large gaps can reflect missed frames or host scheduling. The measurements do not locate the cause.

If a controller drops out, detailed status keeps the previous rates under **Before loss**. In JSON, look for `recent_disconnects[].wifi_polling` in the device's wireless history or its offline entry. That sample ends at the last wake before the drop and excludes the wait for the disconnect timeout. A new connection starts with fresh counters. A session with less than a second of measurements has no sample.

The history also includes failed startup attempts. Compare `reconnects`, `associated_seconds` and the timestamps of new history entries at the start and end of a test to identify interruptions during play.

Compare one controller with two, then repeat with internet traffic if using `--share`. A high polling rate alone cannot establish button-to-input latency.

## Acceptance tests

Run the [controller tests](TEST.md#hardware-test-specification) with the explicit Wi-Fi port on radios from at least two manufacturers. Include two controllers, rumble, reversed reconnect order, idle periods, and repeated start/stop checks. Verify the temporary interfaces disappear on normal shutdown and setup errors. For shared mode, verify continuous traffic on the original Wi-Fi connection before, during, and after play. Repeat under sustained network load. Record successful input separately from AP setup and radio capability advertisements.

To measure latency, use the same physical dual-mode controller, firmware, host, and workload on Xbox Wireless via Wi-Fi, the Xbox USB adapter, and Bluetooth. Use a hardware button-contact reference synchronized to the Linux event clock and timestamp the first corresponding evdev press. Randomize press intervals and rotate the order of the three transports between runs. Keep idle and loaded runs in separate files. Do not substitute poll intervals, driver processing times, or a different controller for the Bluetooth baseline.

Record one CSV row per trial with the exact header `trial,wifi_us,dongle_us,bluetooth_us`. Number trials consecutively from 1. Each latency is a positive integer in microseconds. Leave missed presses empty so the test fails. Collect at least five blocks of 200 presses per transport. The provisional threshold for “close” is at most 1 ms slower than the dongle. Wi-Fi must also strictly beat Bluetooth. Both conditions apply to the median and 95th percentile of every block. Assess each radio and workload separately.

```sh
XAX_WIFI_LATENCY_CSV=presses.csv cargo test --locked --test wifi_latency physical_latency -- --ignored --nocapture
```

The standard suite includes a simulated Xbox One S enrollment and saved reconnect. It uses the existing synthetic certificate exchange and routes the final authentication proof and encrypted reports through the Wi-Fi code. It also checks two-controller isolation, stale keys, sequence wraparound and output queue overflow. The timing test measures 20,000 encrypted frames from an in-memory radiotap buffer to a recording input sink. It excludes radio time, kernel queues, and real uinput delivery.

```sh
cargo test --locked
cargo test --locked linux_wifi_filter -- --ignored
cargo test --locked --release wifi_processing_latency -- --ignored --nocapture
```
