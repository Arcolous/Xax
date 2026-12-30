# Xbox Wireless over Linux Wi-Fi

The stock Linux wireless backend runs on the original and slim Xbox Wireless Adapters. By default, `xax run` watches for USB receivers. Computer Wi-Fi is optional and disabled by default.

[Card compatibility](#wi-fi-card-compatibility) · [Setup](#build-and-check-the-radio) · [Pairing](#pair-and-check-input) · [Troubleshooting](#checking-the-link) · [Wake](#wireless-wake) · [Hardware results](#hardware-results)

## Wi-Fi card compatibility

**Shared** mode lets you use the same card for Wi-Fi and controllers. **Dedicated** mode reserves the card for controllers. Sharing a card can [interrupt your Wi-Fi connection](#observed-sharing-failures).

### Tested with controllers

The counts show how many controllers worked together in [hardware tests](#hardware-results). Higher counts are untested.

| Wi-Fi card | Shared | Dedicated | Pairing and reconnection |
| --- | --- | --- | --- |
| MediaTek MT7922 | 2 controllers | 2 controllers | [First-time pairing](#mt7922-fresh-enrollment) in shared mode succeeded after restarting the controller. |
| Killer Wi-Fi 6 AX1650s | [2 controllers](#killer-ax1650s-shared-mode) | [2 controllers](#killer-ax1650s-dedicated-mode) | In shared mode, one controller reconnected and the other paired. In dedicated mode, one stayed connected while the other was unpaired and paired again. |
| Panda Wireless PAU0B (MediaTek MT7610U) | Untested | 1 controller | [Reconnection](#panda-pau0b-dedicated-mode) worked only when the Wi-Fi interface was down before Xax started. First-time pairing is untested. |

### Cards that need hardware testing

Xax [simulates how Linux drivers report their capabilities](TEST.md#simulated-wi-fi-radios). The chips below are examples from those driver families. Pairing, reconnection and game input still need testing on each model.

| Chips to test | Linux driver family | What the simulations cover |
| --- | --- | --- |
| Intel AX200, AX201, AX210, AX211, BE200, BE201, BE202 | [`iwlwifi`](https://wireless.docs.kernel.org/en/latest/en/users/drivers/iwlwifi.html) | Shared and dedicated modes for MVM and MLD. Separate tests simulate pairing and reconnection. |
| MediaTek [MT7921](https://github.com/torvalds/linux/blob/master/drivers/net/wireless/mediatek/mt76/mt7921/Kconfig), [MT7925](https://github.com/torvalds/linux/blob/master/drivers/net/wireless/mediatek/mt76/mt7925/Kconfig) | `mt792x` | Xax selects Wi-Fi Direct for sharing and an access point for dedicated use. |
| Realtek RTL8852AE, RTL8852BE, RTL8852CE, RTL8922AE | [`rtw89`](https://github.com/torvalds/linux/blob/master/drivers/net/wireless/realtek/rtw89/Kconfig) | Xax checks both modes when the driver allows one or two simultaneous channels. |
| Qualcomm WCN7850 | [`ath12k`](https://wireless.docs.kernel.org/en/latest/en/users/drivers/ath12k.html) | Both modes pass the initial checks. Sharing requires matching beacon intervals. |
| Qualcomm QCA6390, WCN6855 | [`ath11k`](https://wireless.docs.kernel.org/en/latest/en/users/drivers/ath11k.html) | If the driver lacks monitor mode, Xax rules out both modes. |
| Atheros AR9280, AR9380 | [`ath9k`](https://wireless.docs.kernel.org/en/latest/en/users/drivers/ath9k.html) | Xax checks whether the driver allows the interfaces needed for sharing. |

Other cards may work. [Check your card](#build-and-check-the-radio) or [set up Wi-Fi in Xax](README.md#choose-a-radio).

## Build and check the radio

Install Xax with the [current udev rules](packaging/80-xax.rules) before testing with NetworkManager. For a local build, use the [build prerequisites](README.md#manual-dependency-installation) and `cargo build --locked --release`. Substitute `./target/release/xax` for `xax` below and replace `INTERFACE` with the managed Wi-Fi station name.

**Sharing can interrupt Wi-Fi even after Xax exits.** Keep independent access for active tests. These three commands only read capabilities.

```sh
xax wifi probe INTERFACE
xax wifi probe INTERFACE --dedicated
xax wifi report INTERFACE
```

The probes check the shared and dedicated modes respectively. Look for permitted channels, monitor support, interface limits, beacon interval restrictions and the first reason a role is blocked. Xax needs an access point (AP) or Wi-Fi Direct group owner (P2P-GO) and a monitor on the same radio. Sharing also needs a station. A disconnected interface that is still administratively up can occupy a slot.

`wifi report` prints one JSON object without scanning. It includes model IDs, driver, versions and radio capabilities. It excludes network and interface names, addresses, serial numbers, profiles and packets. A successful report means Linux returned capabilities. The driver can still refuse interface creation or fail to deliver packets.

| Report field | Interpretation |
| --- | --- |
| `basic_6mbps`, `basic_rates_writable` | Advertised rates by band and whether Linux lists basic rates as configurable. Check actual rates independently. |
| `monitor_tx_warning` | Known transmit limitations. For example, [brcmfmac](https://codebrowser.dev/linux/linux/drivers/net/wireless/broadcom/brcm80211/brcmfmac/core.c.html#743) can discard monitor transmissions while reporting success. |
| `ap_uapsd`, `new_station` | Capabilities required for driver-managed replies. `controller_uapsd` describes the initial policy. |
| `adaptive_setup`, `adaptation` | Available role, channel, pairing and delivery comparisons. Live settings can restrict them further. |
| `host_managed_timing_recovery` | Whether Xax can measure and adjust the timing of host-managed empty replies. |

For an active check on an idle, disconnected card, run `sudo xax wifi test-radio INTERFACE --dedicated`. Omit `--dedicated` to check sharing. The test creates a temporary AP and monitor, sends closed-pairing beacons for a second, checks the channel and address, then releases both interfaces. Use [guided diagnostics](TEST.md#guided-wi-fi-diagnostics) to test an actual controller or receiver.

## Dongle priority

Use the [tray Wi-Fi menu](README.md#desktop-tray) or enable automatic switching across reboots from a terminal. With several cards, append `INTERFACE` to `sudo xax wifi on`.

```sh
sudo xax wifi on
xax wifi status
```

- **Shared** is the default. The card can serve controllers [while disconnected](#shared-mode-without-a-connection) or [alongside Wi-Fi](#internet-on-the-same-radio). Select it with `sudo xax wifi mode shared`.
- **Dedicated** waits for a disconnected card. Run `sudo xax wifi mode dedicated` to [reserve it](#reduce-background-scans-on-an-idle-radio). Use another interface for internet access.
- `xax wifi mode` shows the saved mode. Changing it restarts a running card service. `sudo xax wifi off` stops and disables the service, even if the card is absent. Turn it off before selecting a different card.

If you unplug a selected USB Wi-Fi card, systemd stops its service. The service can start again when the same interface name and permanent radio address return. A different adapter or a renamed interface requires `sudo xax wifi off` followed by `sudo xax wifi on INTERFACE`.

Plugging in a supported Xbox receiver releases the computer card. The card waits until the last receiver is unplugged, even if a receiver fails to start. Without a receiver, `xax probe`, `xax status` and [controller commands](README.md#main-controls) automatically select the enabled card.

No previous Xbox adapter is required. On first use the card uses its own radio identity. If one Xax profile already contains controllers, the service uses that profile exclusively. **Changes to that profile apply to the original receiver too.** Removing the last controller keeps its empty profile available for pairing. Xax will not merge profiles or choose between multiple populated profiles.

Xax releases held controls and retains each Linux gamepad for up to 30 seconds on disconnect or receiver switch. An active gamepad interrupted by a Wi-Fi transition gets up to 60 seconds. Another switch cannot extend an existing deadline. Input resumes after fresh authentication. A changed identity, nickname or input layout can require a new gamepad. Xax discards rumble requested while disconnected.

Check `xax wifi status` for the reason a service is waiting. Follow a card through a handoff with `xax status --port wifi:INTERFACE --watch --json`. A waiting adapter reports `online: false` with `wifi_service.state`. A failed start includes `reason` and `retry`. After a [reception stall](#checking-the-link), check Wi-Fi before explicitly enabling the service again.

## Pair and check input

Unplug Xbox receivers and check for `shared` or `dedicated` in `xax wifi status`. To reconnect a saved controller, press the Xbox button with pairing closed. For a new controller, start with it off. **Pairing may replace its previous wireless association.**

```sh
xax pair --wait
```

Turn the controller on normally, then hold its pairing button until the light flashes rapidly. If it remembers this receiver, its power-on request can give Xax a head start. `Prepared a directed reply` means the card is ready for sync. You can also press sync without the message.

**If Xax prints `Controller address learned`, leave the session running.** Immediately switch the same pad off and back on, then hold sync again until rapid flashing. On the tested Xbox One controller, briefly removing and reinserting one battery during the first rapid flash worked. Pressing sync again while it was still searching failed. Finish the restart and sync within the original 60-second window. If the window expires, run `xax pair --wait` again.

**If the prompt changes to `Hold sync again on the same controller`, leave the pad on.** Turn it on only if needed. Hold sync until the light flashes rapidly. The tray and terminal show how much time remains.

Use `xax status --watch` to follow the countdown. A directed retry can show a closed pairing window because only that controller can respond. In JSON, check `pairing_restart_seconds` or `pairing_resync_seconds`. Use `xax pair --stop` to cancel.

Look for an encrypted connection, then move a stick and check the report count and the corresponding event device in `evtest`. Repeat with pairing closed after a power cycle. [First pairing](TEST.md#fresh-pairing-without-a-dongle) and saved reconnect are separate tests. A controller can remember a receiver address even after `xax unpair`.

## Foreground sessions

If the installed service is running on this card, stop it before starting a foreground session.

```sh
sudo systemctl stop "$(systemd-escape --template=xax-wifi@.service INTERFACE)"
```

Unplug the receiver and choose **one** command. In another terminal add `--port wifi:INTERFACE` to controller commands, for example `xax status 1 --port wifi:INTERFACE --watch`.

| Goal | Foreground command |
| --- | --- |
| Match the service and its saved mode | `sudo xax wifi run INTERFACE --auto` or `sudo xax run wifi:INTERFACE` |
| Override the mode for one session | `sudo xax wifi run INTERFACE --auto --share` or replace `--share` with `--dedicated` |
| Pair once using the card’s own profile | `sudo xax wifi run INTERFACE --pair` |
| Keep the card selected when a dongle arrives | `sudo xax wifi run INTERFACE --wifi-only` |
| Lock a disconnected card to a permitted channel | `sudo xax wifi run INTERFACE --channel 36` |

Manual sessions without `--auto` default to sharing. `--channel N` and `--pause-nm` imply dedicated mode. If a populated profile already exists, use `--auto` and `xax pair --wait --port wifi:INTERFACE` to avoid creating a second populated profile. Only one radio can advertise a given identity at a time.

Stop with Ctrl-C. Check the network and restart a previously active instance.

```sh
sudo systemctl start "$(systemd-escape --template=xax-wifi@.service INTERFACE)"
```

### Reconnect a controller already paired through Xax

For a read-only session with one saved **adapter** profile, leave the receiver unplugged and run `sudo xax wifi run INTERFACE --dedicated --saved`. Use `--share` in place of `--dedicated` on a connected station. Turn on one controller normally and check for input before starting another.

`--saved` excludes the card’s own profile. Xax uses the unplugged receiver's address on the temporary AP and authenticates each new connection. Pairing and saved preference changes are disabled. A [Chatpad decision](README.md#uncertified-devices) applies only to this connection. Use the automatic service or original adapter for permanent changes.

### Reduce background scans on an idle radio

In dedicated mode, the service, `wifi run INTERFACE --auto --dedicated` and `wifi run INTERFACE --dedicated --saved` with dongle priority pause NetworkManager automatically while the disconnected card serves controllers. This also prevents automatic Wi-Fi reconnection, even while waiting for a controller. Xax pauses management before creating the Xbox interfaces. It leaves the management setting unchanged on unmanaged stations and on versions that cannot clear a temporary override.

A disconnected, unmanaged station can still occupy a radio slot. On a dedicated card using automatic setup, Xax can temporarily bring it down before starting the Xbox AP. Xax restores the up flag only if it changed it and the same interface is still idle and unmanaged. This happens before releasing the NetworkManager pause. The service also records the interface and radio indices for crash cleanup. A station that began down stays down.

For other dedicated sessions, `--pause-nm` requires a managed, disconnected station and NetworkManager and `nmcli` 1.58 or newer. To ignore dongle arrivals and require paused scans, use `sudo xax wifi run INTERFACE --wifi-only --pause-nm --saved`.

Stop with Ctrl-C. Xax clears the runtime override on handoff, errors and normal shutdown, including SIGTERM and SIGHUP. The installed service also checks for an interrupted pause after a crash. It checks the interface name, interface and radio indices, and unmanaged state before clearing the override. If a foreground run was killed with SIGKILL or reported a cleanup error, verify that the same station is still unmanaged because of the test before running `sudo nmcli device set INTERFACE managed reset`.

## Internet on the same radio

Xax checks the station, AP or group owner, monitor, channel width, beacon interval and Linux channel permissions together. On devices with several physical radios, the channel also has to fit the station’s radio mask. On Wi-Fi 7, Xax can use a [single reported MLO link](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#4279). Multiple links or missing channel details prevent sharing.

| Current Wi-Fi connection | Shared mode behavior |
| --- | --- |
| Disconnected | [Run independently](#shared-mode-without-a-connection) while leaving Wi-Fi available. |
| 2.4 GHz | Prefer a compatible 5 GHz AP on the same network. Otherwise share on permitted channels 1, 6 or 11. A successful move leaves normal roaming enabled. |
| 5 GHz | Keep the Wi-Fi connection. Saved controllers may use a [separate Xbox channel](#separate-channel-selection-at-startup). |
| 6 GHz | Require a temporary move to a compatible 5 GHz AP on the same network. Hold it during play and request a return to the original AP on normal exit if the connection still matches. |

Band changes require NetworkManager, `nmcli`, `busctl` and a running wpa_supplicant with roaming support. Xax respects profile locks and checks network name, security and recent scan results before requesting a move. The read-only probe uses cached results. Startup can refresh stale results before controllers connect. Roaming can drop packets even if the IP stays the same.

Xax may temporarily disable station power saving, increasing battery use. It releases temporary restrictions and restores power saving on the same connection after exit, handoff, suspend or a detected stall. Crash cleanup skips the return roam. Xax leaves saved network profiles, routing and the regulatory domain unchanged.

**If Linux marks a 5 GHz Xbox channel as `NO_IR`**, the existing Wi-Fi connection can stay on it, but Xax cannot start a controller network there. On a single radio that supports a Wi-Fi Direct group owner and two channel contexts, Xax can automatically choose a separate permitted channel for controllers. For example, Wi-Fi can stay on channel 149 while Xbox Wireless uses channel 1. Dividing airtime can slow setup and input. Xax checks the Wi-Fi channel again when idle and returns to one channel once Linux permits it. The MT7922 needs a legal shared fallback and waits for a compatible channel.

On the MT7922 with `mt7921e` ([PCI IDs 14c3:0616 and 14c3:7922](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt7921/pci.c.html#19)), Xax requires a Wi-Fi Direct group owner (P2P-GO) for sharing. The [conventional AP configuration caused reception stalls](#observed-sharing-failures) even without controllers. If the driver lacks the required group owner capabilities, Xax refuses to share the card.

Other cards can use a group owner if the AP lacks required capabilities or cannot match the Xbox beacon interval of 100 TU. Both roles use the Xbox beacon. The temporary interface has no IP network, DHCP server or bridge.

### Shared mode without a connection

Leave the card enabled. A blocked radio stays blocked. After NetworkManager finishes startup, Xax can advertise Xbox Wireless and [scan for controllers](#automatic-channel-scanning) on an idle station. If a connection just lost carrier, Xax gives NetworkManager time to recover before starting independently.

When Wi-Fi activates, Xax stops cycling channels. If the radio supports concurrent operation and the actual frequencies and permissions remain compatible, active controllers can keep their association and encryption session. A group owner with two channel contexts can sometimes stay on a different channel. Live handoff on MT7922 still needs both roles on one channel.

An unknown or unsupported target, failed activation or an idle Xbox session causes Xax to release the temporary interfaces and recheck the station. An unfinished pairing ends. If the station disconnects during play, Xax keeps valid controller links when possible. Without NetworkManager it can detect channel changes only after Linux reports them.

### Background scans during play

A single radio misses controller traffic while listening on another channel. Opening the desktop Wi-Fi menu can request a separate scan. Use `xax status SLOT` to check the current channel without requesting one.

- **Connected.** During pairing, setup and play, automatic sharing can change wpa_supplicant’s default `simple:30:-65:300` policy to `simple:30:-65:86400`. It preserves weak-signal scans and can shorten broad network-list refreshes on a strong connection. Custom policies, directed searches and reconnects stay untouched. Xax restores the interval after pairing closes and the last controller disconnects, or when sharing ends.
- **Disconnected with Ethernet.** With NetworkManager and `nmcli` 1.58+, an unambiguous IPv4 default route through a connected physical Ethernet port lets automatic sharing pause scans and auto-connect during saved controller setup and use. The pause covers up to five seconds of immediate reconnect. Losing the wired route or carrier releases it. To make the card available during this pause, run `sudo nmcli device set INTERFACE managed reset`.
- **Foreground comparisons.** `sudo env XAX_WIFI_ALLOW_SCANS=1 xax wifi run INTERFACE --auto --share` allows list refreshes and opts out of the Ethernet pause. Periodic scan deferral on connected Wi-Fi still applies. Manual `--share --saved` leaves background scanning alone.

## Checking the link

**If controllers drop together or Wi-Fi stops receiving, stop sharing and check the Wi-Fi route.** Ethernet can mask a stalled Wi-Fi connection. The guard samples reception outside the input loop once per second. It combines station traffic, beacon progress or fresh AP observations, monitor traffic, transmit failures and controller timeouts. Missing counters or slow input alone cannot confirm a stall.

A confirmed stall stops the service with exit status 69. Xax releases the Xbox interfaces, skips the return roam and leaves recovery to the network manager. It never resets the card. Check `xax wifi status`. Automatic restart is suppressed for the rest of the boot unless you explicitly retry with `sudo xax wifi on`. Use `sudo xax wifi off` to keep it disabled across reboots.

Test the Wi-Fi route before starting Xax, during continuous stick movement, and again after stopping. For example, this explicit check sends a small HTTPS request through the Wi-Fi interface even when Ethernet is the default route. Xax itself never sends these requests.

```sh
curl -q -4 --interface 'if!INTERFACE' --max-time 5 --fail --silent --show-error \
    --output /dev/null --write-out 'Wi-Fi HTTP %{http_code} in %{time_total}s\n' \
    https://1.1.1.1/cdn-cgi/trace
```

Also check throughput and controller reports together under sustained load. A successful short request alone cannot establish that the connection is usable for gaming. If both controllers stop responding together, stop Xax and verify Wi-Fi connectivity before trying to reconnect them.

### Observed sharing failures

MT7922 tests reproduced a receive stall both with a conventional AP and with a group owner. The station could still show an association while receive counters stopped, both controllers timed out and the Wi-Fi gateway remained unreachable after Xax exited. Some runs needed the card reattached to its driver. In one [isolation test](TEST.md#isolate-a-shared-wi-fi-receive-stall), the failure occurred with the AP alone, before adding a monitor or controllers. The trigger remains unknown.

Other runs passed several minutes of gateway checks. A separate download stalled during play even though a short transfer worked before startup. Record network load, station and Xbox channels, scans, carrier changes and the last successful input separately. See [hardware results](#hardware-results).

## Check polling and input rates

Run `xax status --watch` or add the port for a manual card session. For a checkout, use `./target/release/xax`.

```sh
xax status --port wifi:INTERFACE --watch
xax status 1 --port wifi:INTERFACE --watch
```

Circle one stick on each controller continuously for at least 12 seconds. Check the results while moving. The rates appear after one second and use up to about ten seconds of recent activity per controller. The JSON field `wireless.wifi_polling` includes the actual window length.

- **Wake Hz** counts observed QoS polls and accepted data frames. An input frame can take the place of a poll. The original controller's reference trace showed about 125 Hz, or one opportunity every 8 ms.
- **Input Hz** counts main input reports delivered to Linux. It can fall to zero when the controller is idle.
- **Report gap** measures time between delivered primary reports. **Wrong size** (`wireless.input_size_mismatch`) counts primary reports rejected for unexpected lengths and shows the most recent received and advertised sizes.
- **Driver delay** (`wireless.driver_delay`) measures from a successful socket or USB read to Linux input delivery, including Xax’s queue. The median, p95 and maximum cover the last 256 reports in microseconds. Radio transit, kernel queues before the read and game rendering fall outside this interval.
- **Session peaks** (`input_timing`) report the longest time from a monitor packet’s kernel timestamp to the read (`max_queue_us`) and the longest input-loop iteration excluding the socket wait (`max_work_us`). These include setup and other players. Peaks can come from different packets.
- **Wake gaps** show the median, p95 and maximum of the last 256 intervals between wake frames. Large gaps can reflect missed frames or host scheduling.
- **Signal** (`signal_dbm`) uses the strongest receive chain from the last valid sample. Values closer to zero indicate a stronger signal. Treat this as approximate RSSI.
- **Last input** (`last_activity_seconds_ago`) tracks held buttons and movement above the idle thresholds. Resting reports and radio traffic leave the timer alone.

If a controller drops out, detailed status keeps the previous rates under **Before loss**. In JSON, look for `recent_disconnects[].wifi_polling` in the device's wireless history or its offline entry. That sample ends at the last wake before the drop and excludes the wait for the disconnect timeout. A new connection starts with fresh counters. A session with less than a second of measurements has no sample.

The history also includes failed startup attempts. Compare `reconnects`, `associated_seconds` and the timestamps of new history entries at the start and end of a test to identify interruptions during play.

Compare one controller with two, then repeat with internet traffic in shared mode. A high polling rate alone cannot establish button-to-input latency.

### Intel `Unhandled alg` warnings

On the [Killer AX1650s](#killer-ax1650s-shared-mode), the kernel logged `Unhandled alg: 0x3000707` and `Unhandled alg: 0x4000707` while both controllers delivered encrypted input. These warnings alone do not indicate a pairing failure. The card has no controller keys because Xax decrypts and verifies the frames in userspace. The [Intel driver](https://codebrowser.dev/linux/linux/drivers/net/wireless/intel/iwlwifi/mvm/rxmq.c.html#508) logs the warning before Xax receives the frame, so Xax cannot prevent it with a socket filter.

If **Link** shows **encrypted** and **Last report** increases during movement, input is reaching Xax. If reports stop or **Reconnects** increases, compare the disconnect history with `journalctl -b -u 'xax-wifi@*.service'`.

### Measure host timing on other Wi-Fi cards

For a generic card with a saved controller, leave the service off and start a foreground session with timing enabled. The MT7922 and Xbox adapters ignore this setting.

```sh
sudo env XAX_WIFI_TIMING=1 ./target/release/xax wifi run INTERFACE --share --saved
```

Move a stick and try rumble, then stop with Ctrl-C. Xax prints socket packet and drop counts, the median, 95th and 99th percentiles and the maximum of up to 1,024 recent samples per measurement. It keeps no packet contents in the timing history.

Compare monitor timestamp to read, read to first submission and management submission to matching nl80211 status separately. Rejections, truncated reads, socket drops and missing feedback are distinct counters. A monitor read can also be a management frame or TX report. Use the delivered input count to measure gamepad traffic.

Packet and drop counts cover the filtered monitor socket. They cannot detect frames discarded by the firmware. Host submission and status times do not establish when the frame went on air. The [optional USB comparisons](TEST.md#optional-usb-comparisons) let a second radio observe management and QoS traffic. Timing is off by default.

## Receiver isolation

The receiver uses its own USB radio, even if the computer has an active Wi-Fi connection. Install the [udev rules](packaging/80-xax.rules) before plugging it in. NetworkManager combines the radio switches of Wi-Fi devices, including unmanaged interfaces. On Fedora, restoring a saved software block on the Xbox receiver disconnected the computer’s Wi-Fi. The rules now mark only the supported Xbox receivers’ WLAN switches as `xbox-wireless` in udev. Kernel rfkill state, hardware blocks and airplane mode still apply.

The dongle service never calls `nmcli`, changes a radio block or borrows the computer’s card. If a receiver is software blocked, `xax status` and `xax probe` show the unblock command for that USB radio. Use its current numeric ID. Replugging can change it. A running service resumes automatically when the block clears.

The USB device keeps its systemd tag through driver binding so that the device unit stays active until unplug. On external receivers, a separate thread reads the pairing switch and updates the light on changes. The input loop never waits for an LED transfer. The receiver generates the blink pattern in hardware.

Integrated models `045e:02f9` and `045e:091e` may lack a static `mt76x2u` driver match. When one is unbound, Xax checks the USB interface, endpoints and chip revision. It then adds a temporary Linux USB match for that product and interface class and removes it after probing. Linux matches by model, so Xax refuses to add a match when two receivers of that model are present. It leaves existing drivers and matches in place. Integrated boards use `xax pair` and skip the external dongle’s button and indicator commands. This path needs physical testing.

## Receiver startup

On some kernels a warm reboot can leave an MT7632 receiver unbound with `could not get hardware semaphore for ROM PATCH` in the kernel log. On startup, Xax checks the original or slim adapter’s USB identity, chip revision, firmware state and idle radio under an exclusive claim. If the patch is ready and the lock is stuck, Xax releases it and asks Linux to probe that interface once. Xax leaves bound drivers alone. An unsuccessful retry requires a replug.

### Diagnose a receiver connection

Keep the receiver plugged in. Run `xax wifi diagnose --capture`, select the receiver and choose **1** if the controller is already saved or **2** to pair. The [guided tests](TEST.md#guided-wi-fi-diagnostics) cover Linux Wi-Fi on original, slim and integrated receivers. Use [a second card](TEST.md#wireless-capture) to observe an existing session, including direct USB.

In `xax wifi replay FILE --verbose`, find the association that failed. Look for Hello, initial metadata, identity verification, security Finished, key installation, encryption reply submission, protected metadata or protected gamepad capabilities, then input. Transfer events include byte counts. The JSONL steps `encryption` and `confirmed` retain their original names for compatibility. They mean **link key installed** and **encryption reply submitted**. Older session logs called the second step “enabled wireless encryption”. Delivery can still be unknown. Look for fresh protected data to establish that the controller switched.

| Last observed step | What to check |
| --- | --- |
| Association reply | Distinguish no polls, polls without Hello and setup data without a valid Hello. A submitted reply only means Linux accepted the frame. |
| Active status or security timeout | An initial active status timeout precedes authentication. For a security timeout, inspect GIP byte counts and the expected response. A transport acknowledgment alone cannot complete the exchange. |
| `encryption_reply` | Compare matched `status` events with `unmatched_tx`, the first `protected_frame` and `first_rx`. A positive TX status without fresh protected data leaves the controller’s switch to encryption unverified. |
| Protected discovery | Check `setup_tx` for Pause, Identify, retries and metadata ACKs, or `get_capabilities`, `capabilities_ack` and `start` on extended gamepads. Look for a complete response. Polls alone cannot complete discovery. |
| Two-second wireless timeout | Xax accepted no new polls or fresh protected data during that interval. Check for duplicate polls or rejected frames in `protected_setup`. |

An **unmatched monitor copy** can explain that gap. Check the TX result, extra byte count, whether those bytes were all zero and whether the original radiotap layout was accepted. For instance, a 28-byte encryption reply may appear as 32 bytes in a local TX report. This is consistent with [mt76 USB transfer padding](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76x02_usb_core.c.html#46). A matched slim receiver failure with this padding appears as `padded_failure` in `protected_setup`. Check `encryption_reply` for the actual retry. Padded positive reports remain unmatched on all receivers and cannot cancel a retry. The exact bytes sent over the air and the controller’s response require separate evidence.

Match report-relative timestamps, Wi-Fi sequence and traffic IDs to the capture. Compare `local` and `observer` coverage, drops and channel changes before interpreting missing frames. `delivery` events identify candidate matches. ACKs have no sequence numbers. `host` events help separate earlier driver probe failures from power or driver events during the trial. See the [slim receiver timing test](TEST.md#slim-receiver-timing-test) for a controlled comparison.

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

The original adapter woke a sleeping PC from a paired controller and resumed encrypted input without a replug. Multi-day operation has simulation coverage only. The [listener tests](TEST.md#wireless-wake-listener) check discovery while awake. The [USB port](firmware/wake/README.md#usb-port-wake-from-a-saved-controller) and [system suspend](firmware/wake/README.md#one-system-sleep-cycle) tests use short listening windows.

### Computer Wi-Fi and suspend

**Computer Wi-Fi wake is off by default. No card has verified controller wake yet.** The installed service normally releases the card for suspend and starts a fresh session on resume. Run `xax wifi probe INTERFACE` or add `--dedicated` to inspect WoWLAN, hardware wake and role support without changing any settings.

| Association wake | Meaning |
| --- | --- |
| Expected | The prerequisites are present and the upstream driver requests AP association wake events. This is a driver hint, with physical testing still required. |
| Experimental | The prerequisites are present. Firmware behavior for controller startup is unknown or previous attempts were unsuccessful. |
| Unavailable | A required feature is missing or the selected mode cannot safely keep an AP during suspend. The probe gives the reason. |

Start with a saved controller that already works on an idle dedicated card. Use the installed Xax sleep hook, stop the card service and run the [one-cycle test](TEST.md#test-controller-wake-on-a-computer-card) before trying a longer foreground session.

```sh
sudo xax wifi test-wake INTERFACE --dedicated
sudo xax wifi run INTERFACE --auto --dedicated --wake
```

`--wake` lasts for that foreground session. Automatic mode falls back to ordinary suspend when unavailable. Shared wake needs a concurrent AP, a stable station on a compatible channel and magic-packet support. Wi-Fi Direct group owners and temporary moves from 6 GHz are excluded.

A saved pad sends an association request to the Xbox AP. Ordinary [WoWLAN packet patterns](https://codebrowser.dev/linux/linux/include/uapi/linux/nl80211.h.html#NL80211_WOWLAN_TRIG_PKT_PATTERN) match Ethernet-format data. Xax requests an available wake trigger to enter the driver's suspend path. Actual wake depends on firmware keeping the AP active and signaling an association. **Unrelated wireless traffic may wake the PC.** Fresh authentication is still required for input.

Xax leaves existing WoWLAN settings intact and checks ownership before clearing its trigger and restoring the device policy. After a forced kill or cleanup warning, compare the probe with your original settings before retrying. Two [MT7922 sleep trials](TEST.md#computer-wi-fi-wake-experiments) required manual wake. An unchanged AP, interrupt or successful reconnect alone cannot establish controller wake.

## Automatic channel scanning

USB receivers and disconnected cards move the Xbox beacon among permitted 5 GHz and 2.4 GHz channels while idle. This works even when network scans are paused. `xax wifi probe INTERFACE --dedicated` shows the available channels. A fixed `--channel N` or one-cycle `test-wake` keeps one channel.

- **Startup.** A receiver favors the resume channel, then its last working channel. A disconnected card checks its own saved channel and any borrowed profile. Disconnected shared mode prefers a permitted 5 GHz channel within the selected role. A card never overwrites the dongle’s preference.
- **Reconnect.** With saved controllers, a confirmed or resume channel normally gets 15 seconds. An unconfirmed choice usually gets five seconds. Xax then listens for one second per empty channel, or at least two seconds after replying to a saved controller’s probe. Pairing stays closed. An empty scan returns to the preferred channel after a minute.
- **Pairing.** On an idle radio the preferred channel gets the first 15 seconds, then each new beacon gets two seconds. The window closes after one minute. The radio holds the channel during setup, verification and play.
- **Saving.** Only encrypted gamepad input updates the preference. Read-only `--saved` sessions keep changes in memory. Direct USB shares the receiver’s preference but scans its own calibrated list. Without a usable saved channel it starts on the factory choice and scans every two seconds.

Connected sharing uses one Xbox channel at a time. It can [start on a separate channel](#separate-channel-selection-at-startup) or [keep one during activation](#shared-mode-without-a-connection). Searching for controllers never moves the internet connection.

## Automatic channel optimization

On a receiver or disconnected card with multiple permitted channels, Xax can change the starting channel of a reconnect scan after the last controller loses its link. The controller must have delivered encrypted input. Optimization never interrupts play, setup, pairing or verification. Receiver trigger tests disable optimization.

Two link losses on the same channel within two minutes qualify. On Linux Wi-Fi, a receive timeout also qualifies after two consecutive five-second windows with unusually long wake gaps. In each window, the longest gap must reach 50 ms and span at least five average wake intervals. A measured driver delay of 10 ms or more excludes that window. A low input rate or weak signal alone cannot trigger a change.

Xax first tries a channel with recent smooth traffic for that controller, then considers unmeasured channels in its normal scan order. It excludes channels with a recent loss or a poor latest window from that first choice. If none qualify, Xax keeps the current channel. Automatic changes are at least 30 seconds apart.

The scan starts with pairing closed and stops on successful input. An empty scan returns to the previous preference after one minute. Direct USB uses its calibrated channel list. No network scan or separate test traffic is required.

Run `xax status SLOT` to see [connection history](#check-polling-and-input-rates), the last automatic change and its reason. The reported change is the first channel tried. **Channel** shows the current one.

### Automatic audio channel selection

The automatic service measures normal headset playback without sending test audio. On a dedicated or disconnected card, it can compare permitted channels at startup or after every controller has been gone for 30 seconds. A new probe from a saved controller restarts that wait.

Xax scores each headset using the worse of local drops and reported transmission failures. A minute of continuous playback with at most 0.5% loss is healthy. Repeated loss across several five-second intervals can favor a clearer channel. Xax considers recent scan results, overlap, width and utilization. Missing acknowledgments alone do not count as failures.

Saving a new audio preference requires healthy playback and encrypted input. Scores expire after 24 hours. A single bad period cannot force a retune. Fixed channels, pinned wake sessions and Xbox receivers keep their normal choices.

### Separate-channel selection at startup

At startup the automatic service looks for the least congested eligible 5 GHz channel for saved controllers, even on a new network or a stable shared connection. Xax checks the station after any normal band change and verifies it again after surveying nearby channels. The driver must support the station, a Wi-Fi Direct group owner and the monitor together on two channels. Both channels must permit beacons. First pairing, manual sessions, wake sessions and cards without verified support keep their normal startup policy.

Xax excludes the station’s entire 80 MHz block. For instance, when Wi-Fi is on 149, that also rules out 153, 157 and 161. If Linux has no observations less than 25 seconds old on the permitted alternatives, Xax can start **one passive scan before controller setup**. It listens only on those frequencies. This can briefly slow Wi-Fi. Xax leaves the system’s background scan policy alone and never repeats the survey during play.

If Linux rejects the request as busy (`EBUSY`), Xax waits up to 30 seconds for the station’s scan to finish or stop. It then checks the cache again, even if the notification was lost. Recent observations on any permitted alternative let Xax skip its own scan. Otherwise Xax rechecks the station, card capabilities and channel permissions before retrying the same request once. A second busy response leaves Xbox Wireless on the shared channel. Xax never cancels the station’s scan for this check.

If scanning fails without fresh observations, Xax stays on the shared channel. Otherwise it compares overlap, utilization and recent failures and tries one alternative per service run. Even a clear channel shares airtime with the Wi-Fi station.

A silent channel gets 14 seconds. If a saved controller starts setup, Xax allows retries within a 22-second window and up to 30 seconds overall. Once a controller connects, a second player's failed setup cannot cause startup fallback.

Sustained audio losses relative to a recent shared-channel baseline can schedule a return to sharing. Xax waits until all controllers disconnect or all are demonstrably idle for 60 seconds with neutral controls and paused audio. A held stick, rumble, headset use or setup prevents the switch. Reconnecting can take several seconds. External Wi-Fi changes or driver failures can still force a restart.

## Passive optimization in shared mode

During play, shared mode learns from existing controller traffic without sending probes, requesting scans, changing the router’s channel or asking Wi-Fi to roam. A degraded rating allows one extra check of the [background scan policy](#background-scans-during-play) during play. The rating can influence a later startup. It never moves a live controller or triggers a roam. [Separate-channel trials](#separate-channel-selection-at-startup) keep their results separate from the shared rating.

Run `xax status SLOT` to see the current rating, scored windows and established link losses. The JSON field is `passive_channel`. Xax starts each session in **learning** and scores each controller separately in five-second windows after encrypted input.

- At an average of **one or more gamepad reports per second**, a wake gap counts if it lasts at least 50 ms and spans at least five average wake intervals.
- At any input rate, a gap of **at least 500 ms** spanning at least three average wake intervals counts. This catches repeated long pauses even when they slow the average polling rate.
- Otherwise, a window with fewer than one gamepad report per second is neutral. Headset traffic and another player’s input do not make a resting controller active. Missing wake measurements or a driver delay of at least 10 ms also make a window neutral. Neutral windows break that controller’s streak and stay visible in its health history. They add nothing to `windows` or `stalled_windows`.

Three consecutive clean windows on the same controller establish **stable**. Two consecutive windows with long wake gaps on one controller or two qualifying last-controller timeouts within two minutes establish **degraded**. Sustained headset delivery problems on the shared channel can also lower the rating. A new stable rating requires two minutes clear of a loss or degraded reading. Normal inactivity, failed setup and pairing don’t count as losses.

The interface watcher saves ratings by physical card, network name and channel. A private `.shared-channels` file in the Xax state directory holds at most 48 ratings per card, with a network name digest and timestamp. Shared ratings expire after seven days. Separate-channel results expire independently after one day. No controller addresses, access point addresses or network names are stored in that file. A read-only `--saved` session measures the link without updating the file. If the station omits its network name, measurements stay in memory.

Ratings can break a tie when choosing a [5 GHz access point at startup](#internet-on-the-same-radio). Among fresh, permitted access points on the same network within five signal points of the strongest candidate, Xax prefers stable channels, then unrated channels, then degraded channels. Signal strength decides equal ratings. A missing or stale preferred candidate cannot cause another scan.

## Automatic setup on computer cards

Xax selects delivery policies from the Linux driver, hardware IDs and live capabilities. Check the [card-specific rules](src/session/wifi/hardware/) before applying a result from one card to another. Xbox receivers, MT7922 PCI `14c3:0616` and `14c3:7922`, and Intel PCI `8086:43f0` keep measured setup policies. OEM MT7922 `0b48:7922` retains its own rate comparisons and Identify retries.

| Stage | What Xax can try on an adaptive card |
| --- | --- |
| Radio setup | After a definite refusal, clean up and recheck the card, roles and permissions. Retry once with another eligible AP role or permitted dedicated channel. |
| Pairing | Normally reply through the AP. An explicit failure can allow a monitor retry at 6 Mb/s. A directed power-on hint or two missed replies can allow a temporary station entry and a [restart or resync](#pair-and-check-input). |
| Association without polls | Repeated requests without any poll can move the other band earlier in a later dedicated scan. |
| Polls without Hello | With pairing closed, two stalled associations with at least 128 sustained polls over two seconds each can trigger a different rate policy on the next association. After both host policies stall, a capable card can try a driver queue once. |
| Identify or setup timeout | A queued Identify retry can compare driver-selected rates. Repeated timeouts can change the next association’s delivery method. Authentication failures never select a new method. |

On most `iwlwifi` cards advertising station creation and AP-side U-APSD (unscheduled automatic power save delivery), Xax creates a station for each admitted controller on the Xbox AP. The controlled port stays closed and Xax keeps the keys in userspace. Xax queues Identify during Hello. The next [controller poll releases queued data](https://codebrowser.dev/linux/linux/net/mac80211/sta_info.c.html#2243), and Linux supplies empty replies. Xax leaves the rate to the driver because the [power-save queue](https://codebrowser.dev/linux/linux/net/mac80211/tx.c.html#511) stores a timestamp in the [same space as the injection rates](https://codebrowser.dev/linux/linux/include/net/mac80211.h.html#1260).

On Intel PCI `8086:43f0` with `iwlwifi`, Xax answers controller polls directly from the start and leaves rate selection to the driver during setup and play. This applies to pairing and saved connections in shared and dedicated mode. In a [shared channel 161 trial](#killer-ax1650s-shared-mode), switching only after a stall failed. Starting with host replies worked. The initial pairing reply still goes through the AP.

Xax can reuse a configuration after the same controller reconnects and delivers encrypted input with matching settings. A pairing route also needs clear acknowledgment and completed pairing. It rechecks the card, kernel, driver, firmware and capabilities. A read-only `--saved` session leaves preferences unchanged. Unpairing removes that controller’s delivery preferences.

### What the controller expects

On a host-managed link, each controller has its own command queue. A fresh poll can carry a command, or an empty QoS reply when no command is pending. With U-APSD the driver handles the empty replies. Xax processes valid incoming reports immediately.

During play on a host-managed link, Xax answers a fresh protected frame with the More Data flag promptly, even if the normal interval between empty replies has not elapsed. That gives the controller a chance to release queued messages during a stream of stick reports. Xax normally sends the acknowledgment for a periodic `0x1f` request on the next wake. See the [Series X|S exception](#series-xs-on-the-mt7922) for slow polling. The driver still handles empty replies on U-APSD links.

- **GIP v1.** Protected discovery normally starts with Pause and Identify. Retries send Pause, START and Identify. On host-managed Wi-Fi a controller that kept polling without returning protected metadata can get one final idle Identify attempt. See the [metadata retry tests](src/session/wifi/tests/metadata_retry.rs).
- **Extended GIP v2.** Some controllers disconnect on Pause. With a Microsoft credential and extended commands in both directions, Xax keeps the primary gamepad active and requests encrypted [Get Capabilities](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/817c9a60-4630-4c1e-a202-fc27180f7195) before START.
- **START confirmation.** A valid main report or a complete encrypted [full-power status](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/aa802f5f-3df0-410d-b7af-1be1f56ab030) can register the pad. Guide, Share and separate paddle updates alone cannot confirm START. Xax retries unanswered START up to three times at 500 ms intervals before disconnecting that gamepad.

An explicit negative TX report for the first encryption reply can trigger a single retry during protected discovery. A positive match or fresh protected packet cancels the retry. For an interrupted setup, check [receiver diagnostics](#diagnose-a-receiver-connection) before assuming delivery failed.

### Choosing the empty reply interval

On the MT7922, two original Xbox One controllers were tested at three minimum intervals with both sticks moving on channel 36 and `--pause-nm` enabled. Each row covers four seconds. Input rates come from the Linux delivery counters, and the wake gaps use the radio's receive timestamps.

| Minimum interval between empty replies | Input Hz, pads 1 / 2 | 95th percentile wake gap | Longest wake gap | Acknowledged empty replies |
| --- | ---: | ---: | ---: | ---: |
| 30 ms | 114.5 / 116.2 | 11.9 / 11.2 ms | 24.5 / 18.3 ms | 118 of 118 / 117 of 118 |
| 62 ms | 119.0 / 119.0 | 10.6 / 10.4 ms | 16.6 / 16.3 ms | 60 of 60 / 61 of 61 |
| 94 ms | 118.7 / 119.5 | 9.1 / 9.1 ms | 16.4 / 16.8 ms | 38 of 40 / 37 of 40 |

Xax defaults to **62 ms** because it delivered similar input rates to 94 ms with fewer missed acknowledgments. This limits only optional empty replies. With multiple controllers sharing an active Wi-Fi connection, spacing starts once Xax sends START to each pad. Other sessions normally start spacing after input is ready.

A fresh poll can still carry the next queued command. During setup retries Xax can begin spacing empty replies earlier for that controller. This choice leaves ordinary Wi-Fi acknowledgments and driver-managed delivery alone.

### Series X|S on the MT7922

The 62 ms interval above worked for the original Xbox One pads. On shared channel 161 a Series X|S (`045e:0b12`, firmware 5.9.2709.0) repeatedly stopped transmitting for about 200 ms and requested reassociation. An independent receiver saw those requests even when the Series was the only controller. In a sweep with the stick moving, the receiver saw five long input gaps at 62 ms spacing, four at 30 ms, one at 14 ms and none with a reply on each wake. Each setting ran for seven seconds.

On MediaTek PCI `14c3:0616` and `14c3:7922` using `mt7921e`, Xax answers each available Series wake. Commands take priority. Only the optional empty QoS reply requests a single transmission. Repeated copies of old empty replies could otherwise compete with the next setup command. The saved identity selects this behavior before Hello and the live controller identity takes precedence during discovery. Authentication and link timeouts stay unchanged.

To check this behavior, leave the connected pad untouched for at least 20 seconds, then circle a stick continuously for 15 seconds. Repeat once. Check the first few reports as well as sustained input, reassociation and timeouts. A slow polling rate at rest is normal. During a separate burst of 140–168 ms gaps the controller kept transmitting while the card missed reports and beacons. That pattern warrants checking the shared radio for scans.

### Direct empty replies

Each saved controller with an accepted primary gamepad layout can try its own temporary station entry on the private Xbox AP. The card must support adding stations and AP U-APSD, and Xax must own that controller’s reply queue. Pairing, guided diagnostics, split channels, driver-managed queues and USB receivers keep their existing paths.

The temporary entry lets the driver handle optional empty replies quickly. Xax removes the recipient’s entry before sending queued commands and continues reading input during removal. Each controller qualifies independently. Xax looks for 64 fast intervals in fresh authenticated input before announcing `confirmed direct empty replies`. A refusal, prolonged silence, repeated backlog or stalled confirmation can return that pad to host timing.

Accessory discovery pauses the trial for that controller. An approved Chatpad, capture-only headset or idle headset can share the direct path. Key and microphone packets cannot establish gamepad timing. Mono and stereo playback reserve the command path even when muted. After playback stops or an accessory is unplugged, Xax checks fresh gamepad input before publishing a direct profile again. See [hotplug tests](TEST.md#accessory-hotplug-during-direct-replies).

### Automatic timing recovery

The host timing path learns timing for one gamepad at a time on computer Wi-Fi cards where Xax handles empty replies. It works on a shared channel and on an independent card. The Series setting above still selects the initial reply frequency on the tested MT7922 models. Each new association starts with fresh clock measurements. After verified gamepad input, Xax can reuse previously confirmed reply timing for this card and controller.

Xax estimates the fast period from recent single-step input reports or, during setup, controller polls. When Linux returns usable transmit status, Xax measures the time from responding to a wake to the local completion of the matching empty reply. It takes the median of at least five successful observations within one cycle and excludes reported retries. This includes scheduling and driver overhead. A card without usable status starts halfway through its measured cycle. Xax checks the result against fresh input.

Consistently late completions, queued reports and repeated pauses during movement can trigger a reversible timing trial. A single 50 ms gap, ordinary idle polls and duplicate reports cannot start a gameplay trial. Xax checks the return from slower idle polling independently. Fresh wakes replace pending timers and commands take priority.

Look for `Adaptive timing` in the foreground output or service journal. USB receivers and driver-managed U-APSD retain their existing delivery. Predicted host replies require a single controller without active accessories. [Direct replies](#direct-empty-replies) can continue independently on each eligible gamepad, including those with approved Chatpads or capture-only audio. Pairing, split-channel operation and guided diagnostics suspend both methods. Off-channel network scans can still [interrupt play](#background-scans-during-play).

### Saving and rechecking timing

The automatic service and writable foreground sessions save active and idle reply timings independently. Only a verified controller can use its profile. Xax checks the physical card, driver, kernel, advertised capabilities, available firmware version, controller enrollment, controller model and firmware, operating mode, channel, AP role, station state and rate policy. The disconnected part of shared mode appears as `independent`. Returning to connected sharing switches profiles. When the driver omits its firmware version, the live clock checks still apply after reboot.

The watcher writes at most 32 recent configurations per card to a private `.wifi-timing-v1.json` file in the Xax state directory. The input loop does no file I/O. The file contains private matching data. Share the export below instead. A read-only `--saved` session can load timing and recalibrate in memory. It never replaces the stored measurements.

The driver measures the live clock before restoring active timing. A changed report cadence or recurring stalls can invalidate a learned offset. Each new association rechecks direct replies. For a controlled comparison on a generic card, use [guided calibration](TEST.md#calibrate-a-computer-wi-fi-card).

### Sharing timing profiles

```sh
xax wifi export-timing INTERFACE
sudo xax wifi export-timing INTERFACE --output timings.json
sudo xax wifi diagnose INTERFACE --report-only --output diagnostic.jsonl
```

The export prints JSON or creates a new private file. The active driver supplies the live profile during play. Use `sudo` to include saved profiles with the controller off or Xax stopped. An unavailable list appears as `null`, an empty list as `[]`. A missing active or idle measurement also appears as `null`. A system service must be updated before it can publish live timings.

The export identifies the card, driver, kernel, controller model, firmware and radio settings. It excludes network names, interface names, device addresses, enrollment data, matching digests and input values. The card record in a Wi-Fi diagnostic includes the same `timing_profiles` data. Review it with `xax wifi replay diagnostic.jsonl`. Exports are for review and cannot change runtime settings.

A single controller uses the existing `timing_profiles.live` field. With multiple controllers, `timing_profiles.live_controllers` lists confirmed direct profiles by slot number. A slot number identifies a player within the session. When direct replies are confirmed, the live profile includes `direct_report_us`, the current estimated report period in microseconds. A direct reply uses no scheduled offset, so both offset fields in the live profile are empty. Saved fallback offsets stay on disk. Each association rechecks whether direct replies are suitable.

Each confirmed host timing includes the fast report period (`report_us`), observed interval (`interval_us`) and host delay from a real wake until the scheduled reply (`delay_us`). All three use microseconds. A 61 ms delay on a 65 ms idle interval schedules a reply about 4 ms before the next expected wake. It does not measure button latency.

### Comparing recovery without controller presets

Stop the [card service](#foreground-sessions), unplug receivers and use the same card, channel and workload for each run. Choose one command per trial.

```sh
sudo env XAX_WIFI_NO_PRESET=1 ./target/release/xax wifi run INTERFACE --auto --share
sudo env XAX_WIFI_COLD_TIMING=1 ./target/release/xax wifi run INTERFACE --auto --share
sudo env XAX_WIFI_COLD_TIMING=1 ./target/release/xax wifi run INTERFACE --share --saved
```

All three disable the Series preset and guided gameplay calibration. The first still reads and writes learned timing. The other two bypass the timing store. The last uses a read-only adapter profile. On a disconnected card, replace `--share` in the last command with `--pause-nm` if supported.

Look for `controller presets off` and, on a later compatible launch, `restored profile` or `confirmed direct empty replies`. Move continuously for 24 seconds, then repeat the rest and movement check twice. Record setup failures, gaps and disconnects separately.

## Adaptive Wi-Fi stereo

The controller jack needs one 48 kHz stereo period every 8 ms. A normal three-period queue covers 24 ms. When host-managed delivery supplies timely acknowledgments, Xax can send a waiting period between wakes. Real controller wakes and commands take priority. During sustained recovery the queue can hold up to 12 periods for 96 ms. Extra capacity can increase latency during a stall. Missing feedback limits recovery.

On a generic card with one stereo stream and multiple gamepads, Xax can briefly hold a second stereo period until the preceding transmission completes, with a 2 ms fallback. It keeps the change only if the affected player gains at least 10% more reports with fewer long gaps and the other players and audio stay within limits. The comparison is session-only. A player change or worse delivery ends it.

`xax status SLOT` shows local submissions, replacements, expired periods, queue limits and matched stereo acknowledgments. JSON exposes `wireless.dropped_audio_periods` and `wireless.audio_delivery`. Local skips measure audio Xax could not submit. Missing feedback can also reflect a driver that omits or delays TX reports. Check what the listener heard separately.

### Stereo on the MT7922

Xax keeps the headset at 48 kHz stereo. On an MT7922 with `mt7921e`, a USB observer measured 6 Mb/s for stereo despite Xax requesting HT MCS 2. On Linux 7.3.10 the [driver uses the interface entry](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt792x_core.c#L180-L195) when Xax manages a controller without a Linux station entry. The [transmit descriptor](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt76_connac_mac.c#L459-L461) leaves the unicast data rate to the radio.

For [MT7922 PCI devices](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt7921/pci.c#L20-L27) advertising a private control protocol and 24 Mb/s on the current band, Xax marks stereo and chat playback packets with a local protocol in the packet socket address. [mac80211](https://github.com/gregkh/linux/blob/v7.3.10/net/mac80211/tx.c#L534-L544) then requests the [basic rate of the private Xbox AP](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt76_connac_mac.c#L319-L324). Xax sets that rate to 24 Mb/s during playback. A saved controller joining leaves an established 48 kHz stereo stream at 24 Mb/s. Pairing, setup with only chat playback and stopping the last eligible stream restore 6 Mb/s. The protected bytes and internet connection's rate settings stay unchanged.

On shared channel 161 with a Series X|S controller, the observer confirmed 24 Mb/s. The installed build skipped 314 of 4,210 periods (7.5%) with no reconnect during the check. An earlier run at 6 Mb/s skipped 12,165 of 35,570 (34.2%). These samples cover different lengths of time and radio conditions. Playback improved but still crackled.

During another player's rumble, a motor write temporarily removes the Xbox One’s direct entry. Xax spaces optional replies to primary reports by 62 ms while the entry is unavailable and combines redundant extensions of an identical effect. Commands and queued input still take priority.

In a shared channel 149 comparison on `14c3:0616`, a Series controller played stereo while an original Xbox One handled movement and rumble. With both changes, local skips fell from 396/1,003 periods (39.5%) to 73/1,002 (7.3%). Each schedule covered about eight seconds of rumble on the same connection. The result measures scheduling under that workload. The [original Xbox receiver](README.md#wireless-adapters) also delivered clear playback with the same controller and jack, including 11,097 submissions without a local drop.

## Hardware results

See the [receiver and controller matrix](README.md#hardware-compatibility) for physical, simulated and capture coverage. The results below describe individual runs. Driver, firmware, channel, network load and other players can all change the outcome.

### Original Xbox receiver

Two original Xbox One controllers (`045e:02d1`) delivered independent encrypted input, rumble and battery reports on `045e:02e6`. Hardware checks covered re-pairing, button, light, suspend wake and recovery from a reproduced ROM patch timeout. Repeated host reboots, long sessions and suspend current still need testing.

A saved Series controller (`045e:0b12`, firmware 5.9.2709.0) registered 1.03 seconds after association, before its first main report. After the queued-message and More Data fixes it delivered 5,732 reports without reconnecting and stayed connected 21.7 seconds after the last report. Fresh Series pairing remains unverified by this run.

### Killer AX1650s shared mode

On Fedora 45 with Linux 7.3.9, a Killer AX1650s (`8086:43f0`, `iwlwifi`) shared channel 161 with two original Xbox One controllers. One reconnected, the other paired on the first reply and both reconnected after service restart. A ten-second simultaneous movement sample delivered 121.5 and 121.6 reports/s. The [Intel warnings](#intel-unhandled-alg-warnings) occurred while input worked. Later guided trials with a saved controller sometimes needed another sync.

On shared Intel channel 149, two controllers also switched to an original USB receiver on channel 6 and back. In one round trip input resumed about 10.1 seconds after receiver detection and 9.4 seconds after unplug. Both Linux input paths stayed the same.

### Killer AX1650s dedicated mode

Two controllers connected to the Killer Wi-Fi 6 AX1650s in dedicated mode. With both connected, we unpaired one controller and paired it again. The other controller stayed connected throughout.

### Killer AX1650s stereo recovery

On a Killer AX1650s with Wi-Fi on 149 and Xbox Wireless on 36, one Series controller and a wired headset stayed connected. A temporary build compared three schedules during continuous movement on one connection, measuring three windows of about five seconds per schedule.

| Schedule | Local drops / periods | Assisted sends | Input reports/s | Longest input gap |
| --- | ---: | ---: | ---: | ---: |
| Recovery off | 118 / 1,883 (6.27%) | 0 | 97.30 | 34.71 ms |
| Standard recovery | 0 / 1,883 | 1,272 | 97.51 | 34.46 ms |
| Delayed recovery | 0 / 1,882 | 234 | 97.59 | 34.29 ms |

Standard recovery eliminated local skips in those windows. Later, with the controller at rest and recovery enabled, incoming traffic around 27–29 MB/s coincided with 73–76% local drops and wake gaps up to 206 ms. These observations do not establish a bandwidth threshold or audible quality.

### Panda PAU0B dedicated mode

The Panda Wireless PAU0B (MT7610U, `mt76x0u`) reconnected one saved Xbox One controller with the idle station down before Xax started. Channel 36 worked on the first association and delivered 2,218 reports with no reconnect in 63 seconds. Channel 1 took three attempts. With the station up but disconnected, setup repeatedly stopped before Hello. Shared mode and fresh pairing remain untested.

### MT7922 fresh enrollment

On Fedora 45 with Linux 7.3.9, an original Xbox One (`045e:02d1`, firmware 1.1.279.2) paired to a new receiver address on shared channel 161 with no dongle and an empty profile. It needed an immediate controller restart and another sync. Encrypted input arrived 7.09 seconds after the new request, 36.58 seconds overall.

With an empty profile and a **remembered address**, two one-press runs associated in 2.56 seconds and delivered encrypted input in 13.02 and 13.17 seconds after automatic recovery. A silent control also saw an association request at the remembered address without admitting the pad. Use the [temporary address test](TEST.md#reproduce-the-pairing-timing-checks) to distinguish first pairing from that fallback.

### Polling with two controllers

On the MT7922 with two saved original Xbox One controllers, dedicated channel 36, `--pause-nm --saved`, Ethernet and no USB receiver, both sticks moved continuously for 12 seconds. Neither controller reconnected during the sample.

| Controller | Input reports/s | Median wake gap | Worst observed p95 wake gap | Longest observed wake gap | Xax processing p95 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 119.5 | 8.06 ms | 10.91 ms | 16.58 ms | 23 µs |
| 2 | 120.1 | 8.07 ms | 10.97 ms | 16.53 ms | 25 µs |

Input rates use the change in delivered report counts over the entire sample. Wake gaps come from one status snapshot per second, each covering up to 256 recent intervals. The median and processing p95 are from the last snapshot. In a previous 12-second sample with the same options, the two pads delivered 86.8 and 77.8 reports/s with maximum observed gaps of 56.4 and 96.2 ms.

On the MT7922, an Xbox One (`045e:02d1`) and a Series X|S (`045e:0b12`) both confirmed direct replies on channel 161. The 55-second check used automatic shared mode with Ethernet connected, the Wi-Fi station disconnected, no dongle, presets off and saved timings bypassed. Both controllers connected once. Neither requested reassociation during the check. The table covers consecutive delivered primary reports within three movement prompts, excluding gaps across rest periods.

| Controller | Intervals | Median | 95th percentile | Longest | First two reports after each rest, time apart |
|---|---:|---:|---:|---:|---:|
| Xbox One | 2,284 | 8.025 ms | 8.324 ms | 24.296 ms | 8.079 / 8.159 ms |
| Series X\|S | 2,255 | 8.008 ms | 8.444 ms | 24.268 ms | 8.168 / 7.959 ms |

Only the Series switched to slow polls during these rests. The intervals measure delivery cadence after the first observed report. Physical input latency, extended play and sharing with a busy Wi-Fi network remain unmeasured in this check.

### Shared mode results

On an MT7922, two consecutive shared runs moved from 6135 MHz to 5220 MHz (channel 44) and returned to the original access point, with the same profile and IP. Both saved controllers connected on their first attempt each time. The first run measured 118.2 and 117.3 input reports/s. In the second, encrypted input began 3.72 and 3.65 seconds after association. The controllers delivered 119.0 and 118.6 reports/s during 12 seconds of stick movement with no reconnects.

The second run measured Wi-Fi gateway pings separately for each phase. The gateway check ran outside Xax and was bound to the selected Wi-Fi station.

| Phase | Replies / sent | Mean round trip | Longest round trip |
| --- | ---: | ---: | ---: |
| Startup and roam to 5 GHz | 25 / 28 | 170 ms | 1,033 ms |
| Controller connection and play | 221 / 221 | 2.97 ms | 20.3 ms |
| Shutdown and return to 6 GHz | 31 / 33 | 143 ms | 1,062 ms |

In a six-minute follow-up on the same card, one controller stayed connected through two scans and all 360 gateway probes returned during sharing. Both roams were outside the measurement. These runs used only local gateway traffic. See [observed sharing failures](#observed-sharing-failures) for results during downloads.

## Acceptance tests

Run the [controller tests](TEST.md#hardware-test-specification) with the explicit Wi-Fi port on radios from at least two manufacturers. Include two controllers, rumble, reversed reconnect order, idle periods, and repeated start/stop checks. Verify the temporary interfaces disappear on normal shutdown and setup errors. For shared mode, verify continuous traffic on the original Wi-Fi connection before, during, and after play. Repeat under sustained network load. Record successful input separately from AP setup and radio capability advertisements.

To measure latency, use the same physical dual-mode controller, firmware, host, and workload on Xbox Wireless via Wi-Fi, the Xbox USB adapter, and Bluetooth. Use a hardware button-contact reference synchronized to the Linux event clock and timestamp the first corresponding evdev press. Randomize press intervals and rotate the order of the three transports between runs. Keep idle and loaded runs in separate files. Do not substitute poll intervals, driver processing times, or a different controller for the Bluetooth baseline.

Record one CSV row per trial with the exact header `trial,wifi_us,dongle_us,bluetooth_us`. Number trials consecutively from 1. Each latency is a positive integer in microseconds. Leave missed presses empty so the test fails. Collect at least five blocks of 200 presses per transport. The provisional threshold for “close” is at most 1 ms slower than the dongle. Wi-Fi must also strictly beat Bluetooth. Both conditions apply to the median and 95th percentile of every block. Assess each radio and workload separately.

```sh
XAX_WIFI_LATENCY_CSV=presses.csv cargo test --locked --test wifi_latency physical_latency -- --ignored --nocapture
```

For a software-only comparison, `cargo test --locked --release wifi_processing_latency -- --ignored --nocapture` measures 20,000 encrypted frames from an in-memory radiotap buffer to a recording input sink. It excludes radio time, kernel queues and real uinput delivery. See [automated tests](TEST.md#running-the-tests) for simulated setup and input coverage.
