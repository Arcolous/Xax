# Experimental Xbox Wireless over Linux Wi-Fi

**Two saved Xbox One controllers delivered about 120 input reports/s each on a dedicated MT7922.** This experiment is disabled by default. Startup can require retries. Fresh pairing, reliable shared internet, other radio manufacturers and button-to-input latency still need hardware validation.

**Shared mode can interrupt Wi-Fi access even after Xax stops.** On one MT7922, both gamepads and the internet connection stopped receiving at the same time. Only use `--share` with an independent way to access the machine. See [shared radio testing](#internet-on-the-same-radio).

The experiment uses the system's existing Linux wireless driver, a temporary AP for Xbox beacons and management replies, and a companion monitor for Xbox frames. Xax performs the controller protocol, CCMP and input processing in userspace. It needs no custom kernel module, Wi-Fi firmware replacement, Bluetooth stack or Xbox USB adapter. Linux still requires permission to administer the new interfaces, use a packet socket, and open `/dev/uinput`. The examples use sudo only for active operations.

## Hardware results

| Radio | Confirmed | Still open |
| --- | --- | --- |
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

Xax queues commands separately for each controller and assigns one sequence across empty and data replies. A replay test checks the first 65 sequence numbers and the Identify payload. Data frames request HT20 MCS 6 with a long guard interval, as observed during Identify. The driver may choose a different rate. The time when Linux reports an acknowledgment does not establish when the frame went over the air.

The adapter used traffic ID 0. The successful MT7922 test used traffic ID 6 for commands, kept empty replies at 0 and bypassed software queueing on Xax's monitor socket. These changes were tested together. The managed station retains its normal queues. A busy transmit queue can still drop a response.

The queue holds up to 16 outgoing frames per controller. If it overflows, Xax retires only that connection. An unanswered Identify can use one extra wake window. A matching cleartext delivery acknowledgment or a primary metadata response cancels the queued retry. Battery and input reports leave the retry intact. Each protected copy gets a distinct CCMP packet number. Duplicate polls cannot advance the queue. Xax filters duplicate setup frames and processes input immediately after authentication and replay checks. A temporarily busy socket defers the pending command to the next poll while still delivering input.

When the queue is empty, Xax can acknowledge a metadata or authentication fragment during the same wake. This includes the second metadata exchange after encryption. If the controller misses a poll, identical pending authentication messages share one queue entry. A late acknowledgment must pass GIP validation before it can retire an unsent retry.

On `045e:02d1`, a 14-byte primary gamepad report after START can trigger the usual authentication exchange if the active status was lost. Xax discards the report. It still requires credential verification, encryption and protected metadata before enabling input.

## Build and check the radio

From the Xax checkout, use the existing [build prerequisites](README.md#manual-dependency-installation). If NetworkManager is running, its `nmcli` client is needed for the temporary AP. The normal installer and USB services do not enable this experiment.

```sh
cargo build --locked --release --features experimental-wifi
./target/release/xax wifi probe wlp96s0
sudo ./target/release/xax wifi test-radio wlp96s0
```

Replace `wlp96s0` with your managed Wi-Fi interface. The read-only probe checks driver capabilities and permitted channels. The active test starts a temporary AP and monitor, transmits closed-pairing beacons for one second, checks the channel and AP address, then releases the interfaces. It does not pair a controller. Start with an idle radio and keep another way to access the machine during testing.

By default Xax asks NetworkManager to leave only its new AP unmanaged for the lifetime of that interface. It leaves the parent interface under its existing management. Xax does not edit saved networks, routing or the regulatory domain. The kernel owns the temporary interfaces through the creating socket and removes them when it closes. No DHCP server, bridging, internet sharing to controllers or ordinary Wi-Fi client admission is configured.

## Reconnect a controller already paired through Xax

If this computer has one saved Xax adapter profile, disconnect the Xbox Wireless Adapter and run the following with the Wi-Fi radio idle.

```sh
sudo ./target/release/xax wifi run wlp96s0 --saved
```

Power on a controller normally and move a stick. Wait for `first input report delivered` before turning on a second controller. Leave the pairing buttons alone. This mode presents the unplugged adapter's radio address on the temporary AP. It checks the existing device identity through the usual controller authentication process. The saved profile contains identity fingerprints and device preferences. Xax negotiates a fresh link key on each connection.

The profile is read-only. Pairing and adapter commands are disabled, and status remains available. Xax refuses to choose between multiple nonempty profiles, excludes this radio's native profile, and checks for USB receivers both at startup and during use. Stop with Ctrl-C before plugging the adapter back in. A controller associated with the AP still needs to complete authentication, encryption and input delivery.

### Reduce background scans on an idle radio

If you use Ethernet or a second radio for internet, you can temporarily pause NetworkManager on the disconnected station. This prevents NetworkManager from scanning for or connecting to networks on that station during play. Xax checks that the station is disconnected and managed and requires both NetworkManager and `nmcli` 1.58 or later. The option is incompatible with `--share`.

```sh
sudo ./target/release/xax wifi run wlp96s0 --pause-nm --saved
```

Put an optional `--channel N` before `--pause-nm`. Stop with Ctrl-C. Xax removes its runtime override when the session exits, including on SIGTERM, SIGHUP and setup errors. Look for `NetworkManager runtime override removed`. If Xax was killed with SIGKILL or reported a cleanup error, check the device name and state. If the same station is still unmanaged because of the test, clear the override with `sudo nmcli device set wlp96s0 managed reset`.

## Pair and check input

Disconnect the Xbox dongle for this test. Pairing can replace a controller's previous wireless association. To go back, plug in the dongle and pair with it again.

```sh
sudo ./target/release/xax wifi run wlp96s0 --pair
```

Hold one controller's pairing button until the light flashes rapidly. Move a stick. A pairing request or an acknowledged reply alone is insufficient. Look for association, encryption, verified metadata and the first input report. Check that the corresponding event device responds. Press Ctrl-C to stop the driver. Omit `--pair` on subsequent runs for an already bonded controller. The radio has a stable local Xbox address derived from its permanent MAC and uses a separate bond file per address.

In another terminal, use the same feature-enabled binary and specify its Wi-Fi port explicitly. Commands without a port continue to select USB adapters.

```sh
./target/release/xax status --port wifi:wlp96s0 --watch
./target/release/xax status 1 --port wifi:wlp96s0 --json
./target/release/xax pair --wait --port wifi:wlp96s0
./target/release/xax pair --stop --port wifi:wlp96s0
```

The normal controller authentication and bond checks still apply. If all three pairing replies have explicit delivery failures, Xax allows two seconds for a late association before reporting failure. Missing driver feedback alone does not trigger this timeout. If the controller never associates, the exchange stopped before authentication. Record the driver, kernel, channel, controller model, and last successful stage. Stop testing if the existing connection is affected. Restart the foreground session after suspend. USB-specific wake and automatic service recovery are outside the experiment.

## Internet on the same radio

Dedicated mode starts on channel 36 by default and refuses a connected station. Select another advertised channel with `--channel N`. Shared mode requires an existing connection and an advertised simultaneous station/AP/monitor combination. With a saved profile and the adapter unplugged, use the following commands while connected to a compatible network.

```sh
./target/release/xax wifi probe wlp96s0 --share
sudo ./target/release/xax wifi test-radio wlp96s0 --share
sudo ./target/release/xax wifi run wlp96s0 --share --saved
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

The shared-mode guard samples receive counters once per second outside the input loop. It looks for eight consecutive checks with no new station packets, monitor packets or beacons. Xax stops if at least three new transmit failures occurred in that window, or if previously advancing beacon counts froze while the station sent at least three packets. When the radio omits beacon counts and reports no failures, similar outgoing traffic triggers a warning only. A missing station sample clears the observation window. Xax never resets the card or changes network settings to recover it. The guard cannot guarantee internet access or repair a stalled driver.

Test the Wi-Fi route before starting Xax, during continuous stick movement, and again after stopping. For example, this explicit check sends a small HTTPS request through the Wi-Fi interface even when Ethernet is the default route. Xax itself never sends these requests.

```sh
curl -q -4 --interface 'if!wlp96s0' --max-time 5 --fail --silent --show-error \
    --output /dev/null --write-out 'Wi-Fi HTTP %{http_code} in %{time_total}s\n' \
    https://1.1.1.1/cdn-cgi/trace
```

Also check throughput and controller reports together under sustained load. A successful short request alone cannot establish that the connection is usable for gaming. If both controllers stop responding together, stop Xax and verify Wi-Fi connectivity before trying to reconnect them.

## Check polling and input rates

After first input, run either command in another terminal. The first shows both rates for every controller. The second adds wake intervals and driver delays for one slot.

```sh
./target/release/xax status --port wifi:wlp96s0 --watch
./target/release/xax status 1 --port wifi:wlp96s0 --watch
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
XAX_WIFI_LATENCY_CSV=presses.csv cargo test --locked --features experimental-wifi --test wifi_latency physical_latency -- --ignored --nocapture
```

The feature suite includes a simulated Xbox One S enrollment and saved reconnect. It uses the existing synthetic certificate exchange and routes the final authentication proof and encrypted reports through the Wi-Fi code. It also checks two-controller isolation, stale keys, sequence wraparound and output queue overflow. The timing test measures 20,000 encrypted frames from an in-memory radiotap buffer to a recording input sink. It excludes radio time, kernel queues, and real uinput delivery.

```sh
cargo test --locked
cargo test --locked --features experimental-wifi
cargo test --locked --features experimental-wifi linux_wifi_filter -- --ignored
cargo test --locked --release --features experimental-wifi wifi_processing_latency -- --ignored --nocapture
```

To remove the experiment from a build, stop the foreground process and build without `--features experimental-wifi`. The optional implementation lives in [src/session/wifi](src/session/wifi/).
