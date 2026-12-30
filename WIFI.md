# Xbox Wireless over Linux Wi-Fi

The stock Linux wireless backend runs on the original and slim Xbox Wireless Adapters. By default, `xax run` watches for USB receivers. Computer Wi-Fi is optional and disabled by default.

## Wi-Fi card compatibility

**Shared** mode lets you use the same card for Wi-Fi and controllers. **Dedicated** mode reserves the card for controllers. Sharing a card can [interrupt your Wi-Fi connection](#observed-sharing-failures).

### Tested with controllers

The counts show how many controllers worked together in [hardware tests](#hardware-results). Higher counts are untested.

| Wi-Fi card | Shared | Dedicated | Pairing and reconnection |
| --- | --- | --- | --- |
| MediaTek MT7922 | 2 controllers | 2 controllers | [First-time pairing](TEST.md#mt7922-fresh-enrollment) in shared mode succeeded after restarting the controller. |
| Killer Wi-Fi 6 AX1650s | [2 controllers](TEST.md#killer-ax1650s-shared-mode) | [2 controllers](TEST.md#killer-ax1650s-dedicated-mode) | In shared mode, one controller reconnected and the other paired. In dedicated mode, one stayed connected while the other was unpaired and paired again. |
| Panda Wireless PAU0B (MediaTek MT7610U) | Untested | 1 controller | [Reconnection](TEST.md#panda-pau0b-dedicated-mode) worked only when the Wi-Fi interface was down before Xax started. First-time pairing is untested. |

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

## Receiver isolation

The receiver uses its own USB radio, even if the computer has an active Wi-Fi connection. Install the [udev rules](packaging/80-xax.rules) before plugging it in. NetworkManager combines the radio switches of Wi-Fi devices, including unmanaged interfaces. On Fedora, restoring a saved software block on the Xbox receiver disconnected the computer’s Wi-Fi. The rules now mark only the supported Xbox receivers’ WLAN switches as `xbox-wireless` in udev. Kernel rfkill state, hardware blocks and airplane mode still apply.

The dongle service never calls `nmcli`, changes a radio block or borrows the computer’s card. If a receiver is software blocked, `xax status` and `xax probe` show the unblock command for that USB radio. Use its current numeric ID. Replugging can change it. A running service resumes automatically when the block clears.

The USB device keeps its systemd tag through driver binding so that the device unit stays active until unplug. On external receivers, a separate thread reads the pairing switch and updates the light on changes. The input loop never waits for an LED transfer. The receiver generates the blink pattern in hardware.

Integrated models `045e:02f9` and `045e:091e` may lack a static `mt76x2u` driver match. When one is unbound, Xax checks the USB interface, endpoints and chip revision. It then adds a temporary Linux USB match for that product and interface class and removes it after probing. Linux matches by model, so Xax refuses to add a match when two receivers of that model are present. It leaves existing drivers and matches in place. Integrated boards use `xax pair` and skip the external dongle’s button and indicator commands. This path needs physical testing.

## Receiver startup

On some kernels a warm reboot can leave an MT7632 receiver unbound with `could not get hardware semaphore for ROM PATCH` in the kernel log. On startup, Xax checks the original or slim adapter’s USB identity, chip revision, firmware state and idle radio under an exclusive claim. If the patch is ready and the lock is stuck, Xax releases it and asks Linux to probe that interface once. Xax leaves bound drivers alone. An unsuccessful retry requires a replug.

## Automatic channel scanning

USB receivers and disconnected Wi-Fi cards scan the permitted Xbox channels on 5 GHz and 2.4 GHz. Xax moves the Xbox beacon while the radio is idle. This works even when NetworkManager’s background network scans are paused. Use `xax wifi probe INTERFACE --dedicated` to check the card’s channel list and policy.

**Connected sharing uses one Xbox channel at a time.** Automatic sharing with saved controllers [looks for a separate channel at startup](#separate-channel-selection-at-startup). Other sessions normally use the station’s primary channel. A [restricted 5 GHz channel](#internet-on-the-same-radio) can require a separate channel. An [existing controller session](#shared-mode-without-a-connection) can keep its channel when Wi-Fi connects. Xax never moves the internet connection to search for controllers. For a fixed channel on a dedicated card, use `--channel N`. Both choices disable active channel scanning and switching. Shared mode uses [passive optimization](#passive-optimization-in-shared-mode). The one-cycle `test-wake` diagnostic also uses one channel.

With automatic selection, the Linux Wi-Fi backend saves a channel for each physical radio after receiving encrypted gamepad input. A receiver gives its channel from suspend priority over its saved channel. A disconnected card checks its own saved channel first, then the borrowed profile’s channel. In disconnected shared mode, Xax first chooses a role that supports the saved channel. Within that role a permitted 5 GHz channel takes priority over a saved 2.4 GHz channel, which stays next in the scan order. If the first choice is unconfirmed, a 5 GHz channel with proven active timing on that role can go first. Without a usable hint, Xax starts on the lowest available 5 GHz channel or uses 2.4 GHz when 5 GHz is unavailable. The card never overwrites the dongle’s preference. A read-only `--saved` run keeps changes in memory for that session.

With paired controllers, the Linux Wi-Fi backend normally waits 15 seconds on a saved channel, a resume channel or the first [audio trial](#automatic-audio-channel-selection). A repeat search among equally ranked, untested 5 GHz audio channels can start with a five-second wait. A search for an alternative to a previously good channel inside a congested block shares five seconds across the clear choices. Other unconfirmed starting channels get five seconds. If no controller connects, it listens for one second per empty channel and at least two seconds after answering a saved controller’s probe. Pairing stays closed. The scan ends when the gamepad is ready or after one minute. A disconnected card with no saved controllers waits for a pairing request.

Direct USB shares the receiver’s saved channel with Linux Wi-Fi. With paired controllers and a saved channel in the receiver’s calibrated list, it listens there for 15 seconds, then scans the remaining channels for one second each. Otherwise it starts on the factory-selected channel and scans every two seconds. An empty scan returns to the preferred channel after one minute. Only encrypted gamepad input updates the saved channel. Receiver trigger tests leave the preference alone.

When you start pairing by command or button, an idle radio returns to its preferred channel for the first 15 seconds. It then listens for two seconds per channel after each new beacon is ready. The pairing window closes after one minute. The radio holds its channel during setup, verification and play.

## Automatic setup on computer cards

Run the usual pairing or reconnect command. Xax can adapt a computer card or USB Wi-Fi adapter to the stage where setup stopped. Xbox receivers, MT7922 PCI `14c3:0616` and `14c3:7922`, and Intel PCI `8086:43f0` keep their measured settings. The OEM MT7922 `0b48:7922` retains its existing host rate comparison and Identify retries. None of these devices uses the new pre-Hello driver trial or reconnect request. Other Intel cards start with driver-selected rates and driver-managed delivery when both station creation and AP-side U-APSD are available. They can try host replies if setup stalls.

- **Radio startup.** If Linux rejects creation of a temporary interface or the Xbox beacon, Xax waits for cleanup and rechecks the card, connection and permitted channels. It can retry once. For a rejected beacon in automatic dedicated mode it prefers another permitted channel on the same role, trying the other band first. Otherwise it checks the alternate role, AP or Wi-Fi Direct group owner. A fixed channel, wake requirement or shared connection still constrains startup. A detected reception stall stops sharing.
- **Idle channel changes.** If Linux explicitly refuses the beacon or basic rate during a scan, Xax checks the station, monitor and permitted channels again. It can try one other channel on the same role. A successful retry removes the rejected channel and any withdrawn channels from this scan plan. The pairing deadline stays fixed. An uncertain result or failed cleanup ends the session.
- **Pairing.** The first request normally gets an immediate AP reply. A definite refusal can use the monitor on a band that supports 6 Mb/s. Xax can use a power-on hint or [recover two missed replies](#pair-and-check-input) within the original invitation. A controller may need another sync or power cycle.
- **Association with no polls.** Repeated association requests without a single poll can move the other band earlier in the next idle scan on a dedicated card. Xax leaves the current channel alone.
- **Polls without Hello.** With pairing closed, Xax checks each saved controller separately on each channel. Two consecutive associations at the same rate policy must each sustain at least 128 polls over at least two seconds without setup data. A busy send, rate change or gap of 100 ms or more breaks the count. Xax then compares the other host rate policy on the next association. A controller starting on U-APSD tries host replies with driver-selected rates.
- **Driver-managed replies.** If both host rates produced sustained stalls, Xax can try U-APSD once on a fresh connection. The card must advertise AP-side U-APSD and station creation. Xax waits for the old slot to close before installing a station. Opening pairing cancels pending comparisons. If Linux refuses the station or the trial ends without setup data, Xax restores the original host policy. Identify retries skip a queue that already stalled or is still in its failure cooldown. Only verified encrypted input confirms the new setting. Other controllers and the channel stay unchanged.
- **Controller delivery.** If the plain Identify retry is still queued, Xax can use driver-selected rates in the second wake window. It sends no extra packet for the comparison. Xax keeps the current rate unless the driver explicitly refuses it or the controller acknowledges the alternate copy. A timeout before encryption can change the starting rate for that controller’s next association. Repeated timeouts can try driver-managed U-APSD when the card advertises both station creation and AP-side U-APSD. If the controller then sends neither polls nor setup traffic, the next association returns to host delivery. A live association keeps its delivery method. Authentication failures never choose a new method.

Xax records a match for the first encrypted input on each association. Once the same controller reconnects and delivers input with matching settings, Xax can reuse the role, channel and station state. A confirmed [saved channel](#automatic-channel-scanning) still takes priority. Xax keeps up to 16 confirmed settings per card and mode. Only a currently paired controller on the matching channel and role uses its learned delivery method and rate policy. Learning a pairing route also requires a clear acknowledgment and completed pairing. After a live switch between shared and independent operation, Xax discards earlier poll evidence and stops recording startup settings. Fresh saved connections can still compare rates locally. Unpairing clears the controller’s delivery preferences. A later enrollment must confirm its own settings.

Among verified configurations Xax favors quicker connections and stable wake intervals. It uses the [same rules for activity and wake gaps](#passive-optimization-in-shared-mode) as the live channel rating. Three consecutive clean five-second windows count in favor of a setting. Two consecutive windows with long wake gaps count against it. Shared operation also requires station receive activity for a quality sample. Two matching delivery failures within 30 minutes lower the setting’s priority for the next 30 minutes. Missing TX status, authentication failures and cancelled pairing do not establish a delivery failure. A confirmed shared reception stall still stops the service. On a later restart Xax can prefer another permitted role on that channel.

The interface watcher writes local `*.wifi-*.json` hints beside the saved channel, separately for each physical card and mode. Fixed-channel sessions have their own hints. The first connection leaves a hashed match value and reply strategy. Each file holds up to 32 recent ratings. Xax ignores ratings and stall history older than seven days. The file contains no credentials, network names or raw controller addresses.

The driver, firmware, kernel and advertised transmit capabilities must still match. If the card does not expose a firmware version, the hints expire on reboot. Xax rechecks the live channel and role before use. A read-only `--saved` session never writes these files. [Guided diagnostics](TEST.md#what-the-suite-compares) can offer to save verified shared or dedicated settings with your permission.

### Optional gameplay calibration

Run `xax wifi calibrate INTERFACE` with a single controller to [compare timing and check a reconnect](TEST.md#calibrate-a-computer-wi-fi-card). Normal sessions never run the guided sweep. A saved setting applies only to the matching controller and radio configuration after setup. Each other controller keeps its own rate and timer. Commands use the next available wake window after any [temporary reply station](#direct-empty-replies) has been released. Driver-managed U-APSD keeps its own timing. [Automatic timing recovery](#automatic-timing-recovery) can adjust optional empty replies during play on host-managed cards.

## Automatic channel optimization

On a receiver or disconnected card with multiple permitted channels, Xax can change the starting channel of a reconnect scan after the last controller loses its link. The controller must have delivered encrypted input. Optimization never interrupts play, setup, pairing or verification. Receiver trigger tests disable optimization.

Two link losses on the same channel within two minutes qualify. On Linux Wi-Fi, a receive timeout also qualifies after two consecutive five-second windows with unusually long wake gaps. In each window, the longest gap must reach 50 ms and span at least five average wake intervals. A measured driver delay of 10 ms or more excludes that window. A low input rate or weak signal alone cannot trigger a change.

Xax first tries a channel with recent smooth traffic for that controller, then considers unmeasured channels in its normal scan order. It excludes channels with a recent loss or a poor latest window from that first choice. If none qualify, Xax keeps the current channel. Automatic changes are at least 30 seconds apart.

The scan starts with pairing closed and stops on successful input. An empty scan returns to the previous preference after one minute. Direct USB uses its calibrated channel list. No network scan or separate test traffic is required.

Use `xax status SLOT` to see the last automatic change and [connection health history](README.md#connection-health-history). The reported change is the first channel tried. Check **Channel** for the current one.

### Automatic audio channel selection

The automatic Wi-Fi service learns from ordinary headset playback. While measuring playback, it sends no test audio, requests no network scan and adds no buffering. A controller at rest still counts as connected. **Xax never changes channels for audio while any controller is connected, joining or pairing.** A better channel can help on a later connection. It cannot repair a cutout already in progress.

On a dedicated card or a disconnected card in shared mode, Xax can use recent audio measurements at startup or after all controllers have been gone for 30 seconds. A saved controller’s probe restarts that wait. Xax uses only the channels permitted for the active interface role. A 5 GHz session stays on 5 GHz for this choice. A card limited to 2.4 GHz can compare its permitted channels.

Xax compares the local drop rate and the fraction of transmissions with reported failures for each headset. The worse rate determines the score. A second headset cannot hide the first one's losses. Xax uses about a minute of continuous playback, excludes setup and ignores a single burst. Scores at or below 0.5% are healthy. Normally, a known alternative must improve the score by at least 0.25 percentage points. Before trying an unmeasured channel, Xax needs evidence of at least 1% loss with problems in three or more five-second intervals.

Xax checks recent Linux scan results before an audio trial. During the idle wait it checks again after 25 seconds, when NetworkManager may have resumed scanning. Xax considers signal strength and advertised channel width. If width information is missing, Xax counts only the primary 20 MHz. For otherwise equal 5 GHz choices it prefers lower reported channel utilization. Missing reports are neutral. These observations estimate congestion and cannot guarantee clear playback.

For example, an 80 MHz network with primary channel 149 and center channel 155 can also use 153, 157 and 161. A previously good channel such as 161 normally stays first. Xax will try clear channels outside that block if a strong, wide network covers both the saved channel and a channel with sustained audio loss in the last hour. Even with an empty scan cache, losses on two distinct channels in the same 80 MHz group in that hour can justify the same choice. A quiet minute updates the score without extending the one-hour timer. Xax prefers healthy playback outside the affected block, then tries unmeasured alternatives with little overlap. If none qualify, the normal fallback rules apply.

A search that displaces a previously good channel or uses results from multiple channels in the block shares five seconds of listening across up to five clear choices. For instance, Xax can listen on 36 for two seconds, then on 40, 44 and 48 for one second each before returning to 161. Driver switching time is additional. Answering a saved controller’s probe on the first stop restores the full 15 seconds from the start of the attempt. Later stops get at least two seconds after a successful probe reply.

Other audio trials normally start with 15 seconds. After sustained loss, the remaining clear choices each get a one-second turn before the saved preference. If the first attempt ends without a connection, the next equally ranked clear channel goes first on a future attempt. When both choices remain eligible, equally ranked and untested on 5 GHz, the repeat attempt can move on after five seconds of silence. The overall reconnect window stays at one minute.

A timeout or manual pairing request returns the idle radio to the saved channel if still permitted. If a driver rejects the AP or monitor interface itself, Xax can still try an alternate supported role. If it rejects a trial beacon or basic rate, Xax retries on the saved channel when available.

Saving the candidate requires healthy playback and encrypted gamepad input. Xax records sustained losses as soon as one headset qualifies, but waits for every active headset before declaring a channel healthy. If the driver reports fewer than 98% of submissions, a healthy result takes about two minutes. Missing reports alone never count as failures. Decisions use the latest measurement even when the change is too small to trigger a disk write. The interface watcher saves scores separately for each physical card and mode. They expire after 24 hours. The files contain no audio, network names or controller addresses.

While the card carries internet traffic on the same channel, sustained audio trouble can lower the [passive rating](#passive-optimization-in-shared-mode) for a future connection. It never requests a roam. Fixed channels, pinned wake sessions and Xbox receivers keep their existing behavior. Changing network modes clears the measurement window.

### Separate-channel selection at startup

At startup the automatic service looks for the least congested eligible 5 GHz channel for saved controllers, even on a new network or a stable shared connection. Xax checks the station after any normal band change and verifies it again after surveying nearby channels. The driver must support the station, a Wi-Fi Direct group owner and the monitor together on two channels. Both channels must permit beacons. First pairing, manual sessions, wake sessions and cards without verified support keep their normal startup policy.

Xax excludes the station’s entire 80 MHz block. For instance, when Wi-Fi is on 149, that also rules out 153, 157 and 161. If Linux has no observations less than 25 seconds old on the permitted alternatives, Xax can start **one passive scan before controller setup**. It listens only on those frequencies. This can briefly slow Wi-Fi. Xax leaves the system’s background scan policy alone and never repeats the survey during play.

If Linux rejects the request as busy (`EBUSY`), Xax waits up to 30 seconds for the station’s scan to finish or stop. It then checks the cache again, even if the notification was lost. Recent observations on any permitted alternative let Xax skip its own scan. Otherwise Xax rechecks the station, card capabilities and channel permissions before retrying the same request once. A second busy response leaves Xbox Wireless on the shared channel. Xax never cancels the station’s scan for this check.

Once Linux accepts a request, Xax waits 1.2 seconds for results. A matching passive scan start notification allows extra time for the station to return home between channels, up to 8 seconds from the request. Xax proceeds as soon as the scan finishes. On timeout it checks the cache once more. A completed passive scan can find quiet channels. If scanning fails or is unsupported and there are no recent observations on the alternatives, Xax stays on the shared channel.

Xax skips strong overlapping networks, highly utilized access points and recent failures. It ranks the remaining channels by current congestion using signal strength, advertised width and utilization, and changes in driver busy and receive counters when available. Within the same congestion and airtime groups, Xax gives lower priority for 30 minutes to a channel with at least 3.5% loss in a full playback measurement. It remains available if the alternatives are busier or ineligible. With equally clear options Xax prefers a guard band over channel 165 next to 149–161. Exact ties rotate every five minutes at startup. A scan can miss silent devices or intermittent traffic. Even a clear channel shares radio time with the station.

Xax attempts one separate channel per service run. **Xax defers an audio-driven channel change until all controllers disconnect or every controller has been idle for 60 seconds.** Reconnecting can take several seconds. A controller used during that reconnect can miss input.

A poor result schedules a possible return to the shared channel. For audio alone, Xax needs a continuous playback measurement from the same card, network and shared channel within the last hour. Loss on the same headset must exceed that baseline by at least three percentage points and at least half the baseline for four consecutive five-second windows. With incomplete acknowledgment coverage on the shared channel, only local drops can trigger fallback. A pause, new association or clean window breaks the streak. Without a recent baseline Xax keeps the working controller link.

A silent channel gets 14 seconds. If setup starts for a saved controller, Xax allows up to five seconds between attempts within a 22-second window. Xax records the time a saved controller leaves during setup, even if it joined and left between two 100 ms checks. A retry that begins before that window closes gets at least eight seconds to finish, with a hard limit of 30 seconds from startup. Each authentication stage keeps its existing timeout. Once one controller is connected, another controller’s failed setup cannot trigger the startup fallback. After the last player leaves, Xax waits for any reserved gamepad’s reconnect grace period before returning to the shared channel.

The idle minute starts after sustained loss and requires healthy links, neutral controls and paused audio on every controller. A button tap, a held stick, rumble, setup or a headset in use prevents the change. If Xax cannot verify a device’s neutral state, it waits for disconnection. A good playback window on the affected controller, pairing, a new session on that slot or an expired baseline cancels the pending move. Xax rechecks the station before recreating the controller network.

Driver refusal, an external change of Wi-Fi connection or loss of the Xbox channel can still force a restart. A confirmed Wi-Fi reception stall still stops use of the card.

Xax keeps results for up to five separate channels per card, network and station channel. A silent startup breaks ties between untested channels and preserves any earlier measurement. If a saved controller starts setup but never finishes, Xax avoids that channel for 30 minutes. An earlier playback measurement on that channel keeps its original 24-hour expiry and can guide selection again after the cooldown.

If there was no playback measurement, failed setup counts as a poor result. A poor result excludes that channel for 30 minutes, then lowers its priority on otherwise equal channels for the rest of the day-long history window. A driver refusal excludes the channel for 24 hours and pauses all separate-channel trials for 30 minutes.

Normally two poor choices within 30 minutes pause separate-channel trials. If Xax also rated the shared channel degraded on that card and network within the last 30 minutes, it can try a different eligible channel at the next startup. Three recent poor choices always pause trials. Each startup still tries at most one separate channel. Separate-channel results cannot create or refresh a shared rating or replace regular channel, timing or delivery profiles.

## Passive optimization in shared mode

During play, shared mode learns from existing controller traffic without sending probes, requesting scans, changing the router’s channel or asking Wi-Fi to roam. A degraded rating allows one extra check of the [background scan policy](#background-scans-during-play) during play. The rating can influence a later startup. It never moves a live controller or triggers a roam. [Separate-channel trials](#separate-channel-selection-at-startup) keep their results separate from the shared rating.

Run `xax status SLOT` to see the current rating, scored windows and established link losses. The JSON field is `passive_channel`. Xax starts each session in **learning** and scores each controller separately in five-second windows after encrypted input.

- At an average of **one or more gamepad reports per second**, a wake gap counts if it lasts at least 50 ms and spans at least five average wake intervals.
- At any input rate, a gap of **at least 500 ms** spanning at least three average wake intervals counts. This catches repeated long pauses even when they slow the average polling rate.
- Otherwise, a window with fewer than one gamepad report per second is neutral. Headset traffic and another player’s input do not make a resting controller active. Missing wake measurements or a driver delay of at least 10 ms also make a window neutral. Neutral windows break that controller’s streak and stay visible in its health history. They add nothing to `windows` or `stalled_windows`.

Three consecutive clean windows on the same controller establish **stable**. Two consecutive windows with long wake gaps on one controller or two qualifying last-controller timeouts within two minutes establish **degraded**. Sustained headset delivery problems on the shared channel can also lower the rating. A new stable rating requires two minutes clear of a loss or degraded reading. Normal inactivity, failed setup and pairing don’t count as losses.

The interface watcher saves ratings by physical card, network name and channel. A private `.shared-channels` file in the Xax state directory holds at most 48 ratings per card, with a network name digest and timestamp. Shared ratings expire after seven days. Separate-channel results expire independently after one day. No controller addresses, access point addresses or network names are stored in that file. A read-only `--saved` session measures the link without updating the file. If the station omits its network name, measurements stay in memory.

Ratings can break a tie when choosing a [5 GHz access point at startup](#internet-on-the-same-radio). Among fresh, permitted access points on the same network within five signal points of the strongest candidate, Xax prefers stable channels, then unrated channels, then degraded channels. Signal strength decides equal ratings. A missing or stale preferred candidate cannot cause another scan.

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

### Computer Wi-Fi and suspend

**Computer Wi-Fi wake is off by default.** Normally Xax releases the card for suspend and starts a new session after resume. The installed service keeps that behavior. USB receiver wake has separate controls.

```sh
xax wifi probe INTERFACE
xax wifi probe INTERFACE --dedicated
```

Both commands are read-only, including on a busy card. The first reports wake for the default shared role. The second checks a dedicated AP. The probe checks AP and monitor support, required management replies, interface limits, available channels, WoWLAN triggers and the device's wake policy. Software monitor mode saves a hardware slot only if the driver still supports monitor mode. The kernel makes the final decision at interface creation.

| Association wake | Meaning |
| --- | --- |
| Expected | The prerequisites are present and the upstream driver requests AP association wake events. This is a driver hint, with physical testing still required. |
| Experimental | The prerequisites are present. Firmware behavior for controller startup is unknown or previous attempts were unsuccessful. |
| Unavailable | A required feature is missing or the selected mode cannot safely keep an AP during suspend. The probe gives the reason. |

**No computer card has verified controller wake yet.** A successful suspend, a Wi-Fi interrupt and fresh input after resume each measure something different. Xax never marks a card verified based on those signals alone.

Start with an idle, dedicated card and a controller that already works while awake. Use the [one-cycle test](TEST.md#test-controller-wake-on-a-computer-card) before trying longer sessions. With the automatic service stopped and the current Xax sleep hook installed, choose one command.

```sh
sudo xax wifi test-wake INTERFACE --dedicated
sudo xax wifi run INTERFACE --auto --dedicated --wake
```

`--wake` lasts for the foreground session. It also works with manual `wifi run` options such as `--saved` or `--channel 36`. Automatic mode falls back to ordinary suspend when wake is unavailable. A manual request reports the reason before starting. Shared wake needs a real concurrent AP, a stable station on a compatible channel and magic-packet support. Xax skips Wi-Fi Direct group owners and temporary 6 GHz roams. [ath12k skips P2P interfaces](https://codebrowser.dev/linux/linux/drivers/net/wireless/ath/ath12k/wow.c.html#482) when setting up wake. A station disconnect during sleep preparation can still prevent shared wake.

On a system sleep request, Xax closes pairing, drains controller power-off commands, discards session keys and brings down its monitor. With saved controllers and a healthy AP it keeps the AP owner, identity and channel. Xax requests an advertised magic-packet trigger or, on a dedicated card only, disconnect wake. These enter the driver's WoWLAN suspend path. The controller sends neither trigger. [ath10k](https://codebrowser.dev/linux/linux/drivers/net/wireless/ath/ath10k/wow.c.html#280), [ath11k](https://codebrowser.dev/linux/linux/drivers/net/wireless/ath/ath11k/wow.c.html#360) and [ath12k](https://codebrowser.dev/linux/linux/drivers/net/wireless/ath/ath12k/wow.c.html#371) separately request association events alongside other AP events. **Unrelated wireless traffic may wake the PC.** Xax cannot limit firmware wake events to saved controllers. Input still requires fresh authentication and encryption.

Xax refuses to replace existing WoWLAN settings. It verifies its trigger and device wake policy before releasing the systemd sleep barrier. After resume or cancellation, it checks ownership before clearing its trigger and restoring the device policy. A replaced radio or conflicting policy stops cleanup. After a forced kill or a cleanup warning, compare the probe with your original settings before retrying. The normal watcher builds a fresh radio session after resume. The one-cycle test also checks whether the same AP survived and can reconnect.

A saved controller sends an 802.11 association request to the closed Xbox AP. Linux [WoWLAN packet patterns](https://codebrowser.dev/linux/linux/include/uapi/linux/nl80211.h.html#NL80211_WOWLAN_TRIG_PKT_PATTERN) match Ethernet-format data. The [MediaTek driver](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76_connac_mcu.c.html#mt76_connac_mcu_set_wow_ctrl) exposes no association-request wake trigger.

In [desktop tests](TEST.md#computer-wi-fi-wake-experiments) on an MT7922 with `mt7921e` and Fedora kernel 7.3.8, the listener recognized a saved association while awake on shared channel 161 and dedicated channel 36. Two S3 trials on channel 36 used magic-packet wake and a pattern built from the captured association, respectively. Both required manual wake. The card's wake counter stayed at zero. Linux still reported the same AP address and channel after resume, but neither 30-second check saw a matching request. After the second run, restarting the normal shared session restored encrypted input.

The host cannot observe its own beacons while asleep. A working implementation needs a radio that continues advertising the Xbox AP, recognizes a saved controller's request in hardware or firmware and signals a system wake. Verify those functions and check for wakes from unrelated traffic before enabling support for a card.

### Receiver tests

The original adapter woke a sleeping PC from a paired controller and resumed encrypted input without a replug. The [receive simulation](tests/wake-rx.c) covers three days of beacons and clock rollovers. Multi-day sleep on physical hardware remains unverified.

See the [listener tests](TEST.md#wireless-wake-listener), [USB wake test](TEST.md#usb-port-wake-from-a-saved-controller) and [system suspend test](TEST.md#one-system-sleep-cycle) for procedures. The timed tests use a short listening window. The installed service listens throughout suspend.

## Dongle priority

Run `xax wifi` to see the current setting and available commands. Use `sudo xax wifi on` to enable automatic switching across reboots. If several cards are available, specify one with `sudo xax wifi on INTERFACE`. Xax lists one managed station per physical Wi-Fi radio, preferring the lowest interface index. You can specify another managed station explicitly. Xbox receivers, APs and monitors are excluded. Check the selected card and its current state with `xax wifi status`. Run `sudo xax wifi off` to stop and disable it, including when the card is unplugged. Switching cards requires turning the service off first.

If you unplug a selected USB Wi-Fi card, systemd stops its service. The service can start again when the same interface name and permanent radio address return. A different adapter or a renamed interface requires `sudo xax wifi off` followed by `sudo xax wifi on INTERFACE`. A reception stall blocks reactivation for the rest of the boot until you check the connection and explicitly enable the card again.

On an upgrade from an installation that recorded only the interface name, keep the selected card connected so the installer can record its identity. If it was absent, reconnect it and run `sudo xax wifi on INTERFACE` once.

**This service is experimental.** The card needs AP and monitor support and a permitted Xbox channel. Use the [tray Wi-Fi menu](README.md#desktop-tray) or `sudo xax wifi mode shared` and `sudo xax wifi mode dedicated` to choose how it runs. Check the saved mode with `xax wifi mode`. Changing the mode restarts only a running card service. A service stopped by the reception guard stays stopped.

- **Shared (default)** [serves controllers independently](#shared-mode-without-a-connection) while disconnected. With Ethernet active, Xax can [defer scans and auto-connect](#background-scans-during-play) on a disconnected station during play. Xax [prefers 5 GHz](#internet-on-the-same-radio) on the same network and supports a compatible 2.4 GHz fallback. On 6 GHz it requests a temporary roam to 5 GHz. **Sharing can interrupt Wi-Fi even after Xax stops.** Keep another way to access the computer.
- **Dedicated** waits for a disconnected card. Xax [scans and optimizes Xbox channels](#automatic-channel-scanning) automatically. NetworkManager and `nmcli` 1.58 or newer [pause scans and automatic connections](#reduce-background-scans-on-an-idle-radio) on this card until it is released. On older versions scans can disrupt play.

Check for `shared` or `dedicated` with `xax wifi status`. With no USB receiver, `xax probe`, `xax status` and controller commands select the enabled card. Pairing stays closed until you request it.

1. For an existing pairing, just turn the controller on. To add one, run `xax pair --wait` and hold the controller’s pairing button until its light flashes rapidly. Cancel with `xax pair --stop`.
2. Run `xax paired` to see saved controllers. Use `xax identify 1` to check slot 1 or `xax status --watch` to follow a switch between radios.
3. To forget a controller, run `xax unpair SLOT` while connected or `xax unpair DEVICE_ID` using its saved ID.

No previous Xbox adapter is required. On first use the card uses its own radio identity. If one Xax profile already contains controllers, the service uses that profile exclusively. **Changes to that profile apply to the original receiver too.** Removing the last controller keeps its empty profile available for pairing. Xax will not merge profiles or choose between multiple populated profiles.

To run the same mode in the foreground, leave the service off and run `sudo xax wifi run INTERFACE --auto` or `sudo xax run wifi:INTERFACE`. Both commands use the saved mode. Add `--share` or `--dedicated` to `wifi run INTERFACE --auto` for a one-session override. Add `--port wifi:INTERFACE` to controller commands in another terminal. For a read-only session with a saved receiver profile, see [the manual checks below](#reconnect-a-controller-already-paired-through-xax).

- Plugging in a supported dongle releases the computer card. With more than one dongle, Xax waits for the last to be unplugged before restarting the card. A startup failure on a plugged-in dongle leaves the card idle.
- If shared setup fails, the tray and `xax wifi status` show the cause and when Xax will retry. Before starting a session, the service checks for changes to the Wi-Fi channel, width, permitted Xbox channels and radio mask. It also watches for a conflicting interface to become idle. Two matching readings of a change trigger a fresh eligibility check, even if Wi-Fi stays connected. After a session or cleanup error, Xax waits for a Wi-Fi link change.
- The automatic service keeps its status port while the radio is idle or changing networks. Use `xax status --port wifi:INTERFACE --watch --json` to follow the transition. A waiting adapter reports `online: false` and a `wifi_service` object. On failure, `retry` distinguishes `channel_change`, `interface_change`, `link_change` and `next_check`. A live session reports `online: true` with its normal controller list.
- If USB discovery fails, Xax keeps the current radio selection until it can check again. It won't start the card on an incomplete scan.
- When a controller disconnects or switches adapters, Xax releases held controls and keeps the Linux gamepad open for up to 30 seconds. A [shared Wi-Fi transition](#shared-mode-without-a-connection) that interrupts an active controller gets 60 seconds. The installed `xax-gamepads.service` holds the devices between radio sessions. A standalone foreground watcher does this while it runs. Input resumes after fresh authentication and protected device identification. Each controller keeps its own device even if players return in a different order.
- An expired timer, a different pairing or a change to the controller’s slot, identity, input layout or nickname requires a new gamepad. Uploaded rumble effects remain available on a reused device. Playback requested while disconnected is discarded.
- Stop a foreground session with Ctrl-C. For manual options such as `--wifi-only`, `--saved` and `--pair`, use `xax wifi run INTERFACE` without `--auto`. The `--pair` flag opens pairing once on the card’s own profile. A later handoff never reopens it. The `--wifi-only` flag ignores dongle arrivals, but only one radio can use a given identity at a time.

Gamepad effects from Linux run in pulses of at most 200 ms. Xax renews sustained vibration after 100 ms and honors changes to a playing effect. The Wi-Fi queue keeps only the newest unsent motor update per endpoint. A queued stop stays valid until sent or replaced, and an expired pulse cannot start when the controller next wakes up.

## Hardware results

| Radio | Confirmed | Still open |
| --- | --- | --- |
| Xbox Wireless Adapter original, `045e:02e6` | Two controllers with encrypted input, re-pairing, rumble, battery reporting, pairing button, indicator light, wake from suspend and recovery from a reproduced ROM patch timeout. | Repeated host reboots, first pairing of a new controller, long sessions and suspend power use. |
| Xbox Wireless Adapter slim, `045e:02fe` | Linux driver support, recorded controller traffic and simulated USB transfers. | Physical pairing, input, button, LED and wake testing. |
| Integrated Xbox receivers, `045e:02f9` and `045e:091e` | Simulated USB layout, chip revision and driver-binding checks. | Both models need physical verification. |
| MediaTek MT7922, `mt7921e`, Fedora 45 | Two saved original Xbox One controllers (`045e:02d1`, firmware 1.1.279.2) delivered encrypted input on dedicated channel 36 and [shared channel 44](#shared-mode-results). One paired in a single sync press twice at a remembered address with an empty profile. It also [paired to a new receiver address](TEST.md#mt7922-fresh-enrollment) on shared channel 161 with no dongle, an empty profile and a controller restart. | Single-pass pairing with an unknown controller, fresh pairing on other channels, sustained downloads while sharing and controller wake from suspend. |
| Panda Wireless PAU0B, MediaTek MT7610U, `mt76x0u` | One saved Xbox One controller delivered encrypted input on [dedicated channels 36 and 1](TEST.md#panda-pau0b-dedicated-mode) when the disconnected station was down before Xax started. Channel 36 connected on the first attempt. Channel 1 needed three. | With the station up but disconnected, setup repeatedly failed before Hello. Shared operation and new pairing remain untested. |
| Killer Wi-Fi 6 AX1650s, Intel `iwlwifi` | On Fedora 45 using [shared channel 161](TEST.md#killer-ax1650s-shared-mode), one saved Xbox One pad reconnected and a second paired on the first reply. Both delivered encrypted input together and reconnected after a service restart. In [dedicated mode](TEST.md#killer-ax1650s-dedicated-mode), unpairing and re-pairing one of two controllers left the other connected. A Series controller on [36 with Wi-Fi on 149](TEST.md#killer-ax1650s-stereo-recovery) delivered input and recovered headset playback across missed wakes. | Multiple headsets, long sessions and suspend. The driver logged [`Unhandled alg` warnings](#intel-unhandled-alg-warnings) in shared mode. |
| [Other computer cards](#cards-that-need-hardware-testing) | Simulations cover Linux interface limits and drivers that lack monitor mode. | Radio setup, controller traffic and latency require live tests. |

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

Xax defaults to **62 ms** because it delivered similar input rates to 94 ms with fewer missed acknowledgments. This limits only optional empty replies. With multiple controllers sharing an active Wi-Fi connection, spacing starts once Xax sends START to each pad. Other sessions normally start spacing after input is ready.

If setup stalls, Xax can begin spacing empty replies earlier for just that controller. Before START this requires a metadata transfer that has already begun and needs a repeated acknowledgment. After START a retry during startup, authentication, encryption confirmation or protected discovery can trigger the same spacing. This applies to receivers and computer cards where Xax answers polls. Driver-managed U-APSD keeps its own timing. Every fresh poll still updates link activity and can carry the next command. Xax processes incoming reports immediately. The radio still handles ordinary Wi-Fi acknowledgments.

Xax accepts two alignment bytes after an empty QoS poll when the driver flags radiotap data padding. If a driver explicitly rejects an optional empty reply with `EOPNOTSUPP` after setup, Xax stops sending empty replies to that controller until it reconnects. Queued commands still use the next available wake window. Silent drops cannot trigger this fallback.

These short samples cannot establish long-session stability, a sustained 125 Hz rate or a button-to-input latency advantage over Bluetooth or the USB adapter. The status field `driver_delay` measures from the Xax socket read to input delivery. Controller scanning, radio transit and kernel queues precede that measurement.

### Series X|S on the MT7922

The 62 ms interval above worked for the original Xbox One pads. On shared channel 161 a Series X|S (`045e:0b12`, firmware 5.9.2709.0) repeatedly stopped transmitting for about 200 ms and requested reassociation. An independent receiver saw those requests even when the Series was the only controller. In a sweep with the stick moving, the receiver saw five long input gaps at 62 ms spacing, four at 30 ms, one at 14 ms and none with a reply on each wake. Each setting ran for seven seconds.

On MediaTek PCI `14c3:0616` and `14c3:7922` using `mt7921e`, Xax answers each available Series wake. Commands take priority. Only the optional empty QoS reply requests a single transmission. Repeated copies of old empty replies could otherwise compete with the next setup command. The saved identity selects this behavior before Hello and the live controller identity takes precedence during discovery. Authentication and link timeouts stay unchanged.

After about ten seconds at rest the Series can switch to 65 ms polls. Its first stick reports sometimes arrived 64–65 ms apart with More Data set. The MT7922 took about 5–6 ms to put an empty reply on air. On channels 161, 44 and 1 a receiver measured medians of 5.340, 5.145 and 5.188 ms with no controller present. Adding a closed WME station on the private Xbox AP reduced those medians to 0.221, 0.223 and 0.230 ms. With a real Series connected, the receiver also showed that the same station could hold back setup commands and protected acknowledgments.

In a 72-second check on channel 161, automatic shared mode ran on the disconnected MT7922 with Ethernet up, controller presets off and the timing store bypassed. The Series connected on its first attempt. Two verified returns from 65 ms polling gave first stick intervals of 8.051 and 8.043 ms. The third movement period began while the controller was already polling quickly. Across all four movement periods, 2,286 Linux stick intervals had a median of 7.977 ms, a 95th percentile of 8.178 ms and a maximum of 16.133 ms. These intervals measure updates after the first observed movement. The check did not time physical stick actuation or test simultaneous internet traffic on the card.

To check this behavior, leave the connected pad untouched for at least 20 seconds, then circle a stick continuously for 15 seconds. Repeat once. Check the first few reports as well as sustained input, reassociation and timeouts. A slow polling rate at rest is normal. During a separate burst of 140–168 ms gaps the controller kept transmitting while the card missed reports and beacons. That pattern warrants checking the shared radio for scans.

### Direct empty replies

Each saved controller with an accepted primary gamepad layout can try its own temporary station entry on the private Xbox AP. The card must support adding stations and AP U-APSD, and Xax must own that controller’s reply queue. Pairing, guided diagnostics, split channels, driver-managed queues and USB receivers keep their existing paths.

With presets off, each controller needs its own [late completion measurements](#automatic-timing-recovery). Xax checks the recipient and sequence of each reply, even when two controllers use identical sequence numbers. The same test applies across gamepad models and card vendors. The Series preset can also start the trial because its single-attempt replies suppress completion feedback. On an MT7922 with this preset enabled, active 48 kHz stereo at the faster rate lets other saved gamepads without accessories try direct empty replies. This covers controllers that switched to single-attempt replies during a setup retry before Xax collected enough timing samples. Xax can carry evidence of late completions into one setup retry on the same radio, controller and channel. A saved offset alone cannot enable this path.

Xax can use the entry while waiting for encryption confirmation and again during play. The port stays closed. Only optional empty replies use the entry. A background worker removes the recipient’s entry before a queued data command can leave on a real controller wake. It gives removals priority and adds entries in turn, with separate association IDs. During removal Xax keeps processing input and answering gameplay polls for all controllers. A repeated keepalive request can share its still-pending acknowledgment. Only sustained rumble or audio extends the pause before restoring the station. When multiple controllers are present, a confirmed controller can skip up to two optional fast replies immediately after sending its keepalive acknowledgment. This leaves room for the other controllers while the entry is unavailable. A command, a slow wake or queued input takes priority.

Xax looks for 64 fast intervals in fresh, authenticated input before announcing `confirmed direct empty replies`. An explicit refusal, prolonged silence, a stalled confirmation, repeated backlogged input or a rejoin after a gap can return that controller to host timing. Other controllers keep their entries. If the kernel leaves ownership uncertain, Xax ends the AP session. It never claims an entry the kernel reported as already present.

An accessory pauses its controller’s trial during discovery. After protected setup, an approved Chatpad with a working keyboard binding, a capture-only headset or a paused headset can share the direct path. Key and microphone packets can carry commands but cannot establish the gamepad’s report interval or confirm recovery. Pending approvals, unknown accessories and failed bindings keep the controller on host timing.

Mono and stereo playback reserve the command path, even when muted. A headset needs a packet every 8 ms and removing a station on the MT7922 can take several periods. Xax keeps the entry off that controller until the headset stops. After five seconds without desktop playback or recording, Xax sends STOP to the headset. New demand reserves the command path again for START before playback resumes. Other controllers remain eligible. On unplug, Xax remembers the controller’s qualification for this association, waits for pending commands to clear and checks fresh gamepad reports before publishing direct timing again. A trailing capture packet cannot reopen the detached slot. A new accessory announcement starts discovery again.

During another player’s playback, a connected gamepad can keep its entry across up to 500 ms of silence, including before the first input after a reconnect. Setup and ordinary play keep the 250 ms limit. Neither changes the two-second link timeout. A reassociation after a gap normally releases the entry. On the shared 5 GHz MT7922 (`14c3:0616`, `mt7921e`) with automatic timing, an original Xbox One (`045e:02d1`) can keep a confirmed entry during another controller’s stereo playback. A reassociation request cannot extend the 500 ms limit. If a previously confirmed controller lost its entry this way, a fresh gamepad report after playback ends allows one new trial on this association. Polls, accessory packets and input from other players cannot trigger it. Driver refusals and repeated stalls still disable the route.

On the MT7922, an unconfirmed direct entry can go silent while another controller joins before playback starts. Xax allows one more attempt on that association if the affected pad has no accessories, reports fresh gamepad input and all controllers finish joining with automatic stereo playback active. A driver refusal or reassociation disqualifies it.

If a headset has recently fallen behind, a second controller with confirmed direct replies can skip one optional empty reply when a fast gamepad report arrives within 4 ms of a speaker submission. Under sustained stereo pressure, an installed entry still awaiting confirmation can also skip one if its last empty reply was submitted successfully less than 16 ms ago. Both cases require a 6–10 ms gamepad interval. Xax processes every report and never uses this rule for consecutive replies, pending commands or wakes advertising queued data.

On the MT7922, an Xbox One (`045e:02d1`) and a Series X|S (`045e:0b12`) both confirmed direct replies on channel 161. The 55-second check used automatic shared mode with Ethernet connected, the Wi-Fi station disconnected, no dongle, presets off and saved timings bypassed. Both controllers connected once. Neither requested reassociation during the check. The table covers consecutive delivered primary reports within three movement prompts, excluding gaps across rest periods.

| Controller | Intervals | Median | 95th percentile | Longest | First two reports after each rest, time apart |
|---|---:|---:|---:|---:|---:|
| Xbox One | 2,284 | 8.025 ms | 8.324 ms | 24.296 ms | 8.079 / 8.159 ms |
| Series X\|S | 2,255 | 8.008 ms | 8.444 ms | 24.268 ms | 8.168 / 7.959 ms |

Only the Series switched to slow polls during these rests. The intervals measure delivery cadence after the first observed report. Physical input latency, extended play and sharing with a busy Wi-Fi network remain unmeasured in this check.

Headset playback can affect both players even when the other player keeps a direct entry. In one Series jack check, the Xbox One’s 95th percentile report interval reached 51 ms. Earlier tests with the Xbox One mono headset saw intermittent format negotiation timeouts and Series disconnects. Check [stereo delivery](#stereo-on-the-mt7922) and input timing separately.

In a follow-up on shared channel 149, the Xbox One chat headset (`045e:0111`) started on both attachments. Both controllers stayed connected through 117 seconds of playback. The Series delivered 4,303 reports and resumed after 24.5 seconds without stick movement. The listener reported clear sound initially and intermittent static and cutouts on a later return. Xax replaced 899 of 14,614 speaker periods before submission. These counters cannot measure over-the-air delivery. The final build’s Series reconnect during playback, Chatpad and capture-only routing have simulated coverage.

The MT7922 is the physically verified card. For another card, compare a cold run with the usual host timing and record setup retries, slow wakes, stick intervals, command delivery and reconnects. Driver support for station creation alone cannot predict latency.

### Automatic timing recovery

The host timing path learns timing for one gamepad at a time on computer Wi-Fi cards where Xax handles empty replies. It works on a shared channel and on an independent card. The Series setting above still selects the initial reply frequency on the tested MT7922 models. Each new association starts with fresh clock measurements. After verified gamepad input, Xax can reuse previously confirmed reply timing for this card and controller.

Xax estimates the fast period from recent single-step input reports or, during setup, controller polls. When Linux returns usable transmit status, Xax measures the time from responding to a wake to the local completion of the matching empty reply. It takes the median of at least five successful observations within one cycle and excludes reported retries. This includes scheduling and driver overhead. A card without usable status starts halfway through its measured cycle. Xax checks the result against fresh input.

Xax can start a reversible trial before the first long pause. It considers replies consistently late when at least three quarters of the recent transmit completions fall in the second half of a cycle and within one eighth of a cycle of their median. The trial affects optional empty replies immediately. Confirmation takes longer because it relies on subsequent input.

* **Starting play.** A recent setup retry or a rejoin after a silence just before the first delivered report can trigger a trial if the poll clock is established. A management frame alone cannot start the trial.
* **Queued reports.** With consistently late completions, two successive fast reports indicating queued data can trigger a trial. Otherwise Xax requires four. Each must advance the report sequence one position and arrive near the measured cadence.
* **Pauses during movement.** Without an early warning, a silence spanning 12–36 measured cycles must follow fast input. Sequence progress must fit the elapsed time. A matching reassociation request in the final five cycles can corroborate one stall. Without that evidence Xax requires two gaps of at least 22 cycles within 12 seconds.
* **Returning from rest.** After fast input, Xax measures slow polls while the controller rests. Three similar slow intervals and consistently late replies allow Xax to anticipate the next wake before movement. The first report following a measured rest can start a trial if it indicates queued data or Xax already confirmed an active timing correction on this link. Without an idle rhythm, at least three of the last four report intervals must span six to ten fast cycles with corresponding sequence progress. At least two must indicate queued data.

During active recovery Xax answers each wake and moves occasional empty replies toward the following wake. It requires a timed submission and 320 fast intervals to confirm the change. Two more stalls close together during a trial can trigger a nearby phase. The search allows two alternatives. Two corroborated stalls within two seconds of one another after confirmation invalidate the active offset and start a new trial. An inconclusive trial or exhausted search restores ordinary pacing and starts a cooldown.

During slow recovery Xax uses the median slow interval to predict the next wake. It initially allows the same transmission time that worked during play. A single missed poll or a brief pair of fast reports can still yield a prediction. Each new wake replaces any pending timers. Only a real wake can arm them and queued commands take priority.

The first report after rest can be followed by a fast report and then another slow gap. With a confirmed active timing, a measured idle rhythm and consistently late transmit completions in this session, Xax can shift the ordinary empty reply to cover the first fast window. It uses the current transmit time to advance the reply by at most one eighth of a report cycle from its active timing. This leaves sustained gameplay timing unchanged.

Quiet polls keep their usual replies. When the first input arrives one fast cycle after a poll, Xax preserves the fast reply while setting a slow deadline in case the controller stays on its idle clock. Each new wake cancels both deadlines. The two deadlines use the existing replies and only the slow one can confirm idle timing. Cards with fast, inconsistent or missing completion feedback skip the adjustment.

When slow input arrives sooner than predicted, Xax can bring the next reply forward even if the last timer was cancelled. It compares the observed gap with the elapsed time implied by the report sequence. This prevents a timer set just beyond the new interval from repeatedly losing the race to the next report.

If the backlog persists, Xax can try two nearby offsets. A measured idle rhythm allows a change after two timed submissions and two slow intervals indicating queued data. When both timings were already confirmed, two fresh reports at the expected slow wakes can also trigger the change without a queue flag. Each must directly follow a timed reply with no intervening poll. During a trial, a gap spanning two slow wakes can count as one observation if the sequence advance agrees and no poll intervened.

Ten fast intervals end the trial. Xax keeps the delay and clock of a recently submitted idle reply, including one just before movement resumed. A proposed delay that never fired receives no credit. A trial expires after 1.5 seconds. A brief burst of input followed by silence can time out without erasing the saved timing. Repeated slow input or a verified change of clock can still invalidate it. Starting a trial on the first report cannot guarantee when the controller will resume fast reporting.

A single 50 ms gap, ordinary idle polls or duplicate reports cannot start a gameplay trial. During setup a saved gamepad with consistently late completions on a direct-capable card can use single-attempt empty replies as soon as Xax accepts its layout. Otherwise, after at least 32 polls Xax can adjust optional replies for a saved controller if it sees late completions while waiting for confirmation or the exchange is already retrying. This includes a retry of the initial metadata request while the controller is still polling. After a failed attempt or established input timeout, the next attempt by that controller on the same channel within 30 seconds can start with single-attempt empty replies. Confirmation requirements, commands and link deadlines stay unchanged.

Look for `Adaptive timing` in the foreground output or service journal. USB receivers and driver-managed U-APSD retain their existing delivery. Predicted host replies require a single controller without active accessories. [Direct replies](#direct-empty-replies) can continue independently on each eligible gamepad, including those with approved Chatpads or capture-only audio. Pairing, split-channel operation and guided diagnostics suspend both methods. Off-channel network scans can still [interrupt play](#background-scans-during-play).

### Saving and rechecking timing

The automatic service and writable foreground sessions save active and idle reply timings independently. Only a verified controller can use its profile. Xax checks the physical card, driver, kernel, advertised capabilities, available firmware version, controller enrollment, controller model and firmware, operating mode, channel, AP role, station state and rate policy. The disconnected part of shared mode appears as `independent`. Returning to connected sharing switches profiles. When the driver omits its firmware version, the live clock checks still apply after reboot.

The watcher writes at most 32 recent configurations per card to a private `.wifi-timing-v1.json` file in the Xax state directory. The input loop does no file I/O. The file contains private matching data. Share the export below instead. A read-only `--saved` session can load timing and recalibrate in memory. It never replaces the stored measurements.

Xax restores no pending timers or packets. A compatible clock must be measured before an active offset is used. Idle replies follow real slow wakes. When the measured interval shifts by more than a sixteenth of a report cycle, Xax preserves the learned lead before the next wake. A larger change beyond half a cycle discards the idle estimate. Repeated input stalls can invalidate one timing while the other stays in effect. Five consistent input intervals on a substantially different fast clock can invalidate both. A new candidate has to earn confirmation again.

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

To retain learned timings while disabling the Series preset and guided gameplay calibration, stop the card service, unplug the receiver and run

```sh
sudo env XAX_WIFI_NO_PRESET=1 ./target/release/xax wifi run INTERFACE --auto --share
```

Look for `controller presets off`. After movement and a return from rest, repeat the launch on the same channel and look for `restored profile`. If the card confirms direct replies, expect `confirmed direct empty replies` instead of a restored offset. This command uses the writable automatic profile.

For a cold run of automatic shared mode, use the command below. It bypasses the Series preset, guided gameplay calibration and both reading and writing the timing store. Automatic channel selection and network management remain active.

```sh
sudo env XAX_WIFI_COLD_TIMING=1 ./target/release/xax wifi run INTERFACE --auto --share
```

To test recovery with the Series defaults temporarily disabled, use a saved controller in a foreground session with the service stopped and the receiver unplugged. For a connected Wi-Fi card, run

```sh
sudo env XAX_WIFI_COLD_TIMING=1 ./target/release/xax wifi run INTERFACE --share --saved
```

On a disconnected card use `--pause-nm` in place of `--share`. Check for `controller presets off`. This also bypasses any saved gameplay calibration for this run. This comparison can reproduce the original pauses or a setup timeout. Move continuously for 24 seconds, then repeat the rest and movement check above twice. Compare the same channel and sharing mode with and without the variable. Count setup failures, sustained report gaps and disconnects separately. Logged delays are host scheduling offsets. Use an independent receiver to measure when a reply actually reached the air.

### Recovery and interference

A single-controller trace caught a reassociation request and a 4.22 s gap. Xax now answers directed probes on the encrypted link and replies to reassociation requests for existing peers. These management frames do not restart authentication, reset packet counters or extend the link timeout. A follow-up test confirmed a successful reassociation. Earlier tests on channel 165 also saw disconnects after one of two controllers was switched off. That scenario still needs retesting.

On shared 5 GHz with automatic timing, the `14c3:0616` MT7922 can also recover an early departure by a saved original Xbox One (`045e:02d1`). The controller sometimes leaves within 80 ms of its power-on request, before sending setup data and with at most one poll. Xax releases the slot immediately. If the same controller asks to reassociate, Xax can answer up to twice within four seconds of power-on. Each attempt starts a fresh connection with the usual admission and authentication checks. A controller that only repeats full power-on requests still follows the ordinary connection sequence.

The same retry applies during an automatic [separate-channel trial](#separate-channel-selection-at-startup). It requires no direct reply station. With two saved controllers, starting the Series X|S first can keep the selected channel available while the Xbox One retries. The [MT7922 check](TEST.md#mt7922-xbox-one-reconnect-and-series-headset) saw early departures on both separate and shared channels.

On the MT7922, repeated scans lasting about 13 seconds each left neither controller ready after a minute on channel 36. Using the same build with scans paused, both delivered encrypted input on their first association, after 3.56 and 3.85 seconds. Over the next 12-second sample they delivered 121.1 and 120.4 reports/s with no reconnects. Changing the startup rate alone had not resolved the timeouts.

Before empty replies were spaced, a two-stick test on channel 36 overlapped a NetworkManager scan. It measured 65.2 and 66.7 input reports/s with wake gaps around 175 ms. When management of the disconnected station was paused, both controllers reached 88.7 and 93.5 reports/s during a later sample in the same session. Other stalls still occurred, so scans alone do not explain the issue.

### What the controller expects

During rapid stick movement, a controller can send a queued status or acknowledgment request alongside the input stream. In the One S and Elite Series 2 recordings, some uplink QoS data frames use the Xbox receiver address with the locally administered bit cleared in address 3. The receiver address in address 1 stays unchanged. On a Series X|S controller, filtering those messages discarded acknowledgment requests during movement. Xax accepts this destination only for uplink QoS data and verifies protected frames with the original header and the same replay counters. Polls and management frames retain their usual address checks.

During play on a host-managed link, Xax answers a fresh protected frame with the More Data flag promptly, even if the normal interval between empty replies has not elapsed. That gives the controller a chance to release queued messages during a stream of stick reports. Xax normally sends the acknowledgment for a periodic `0x1f` request on the next wake. See the [Series X|S exception](#series-xs-on-the-mt7922) for slow polling. The driver still handles empty replies on U-APSD links.

On channel 36, a capture of the original adapter and the same controller showed a wake interval of about 8 ms. The adapter answered the controller's Hello with an empty QoS frame numbered 63. It sent Identify on the next poll, about 120 µs after that poll, using frame number 64 and payload `04 20 01 00`. The controller began returning metadata on the next wake. These timings describe one setup exchange. They do not measure button latency.

Xax queues commands separately for each controller. By default it assigns one sequence across empty and data replies. A replay test checks the first 65 sequence numbers and the Identify payload. Xax normally requests the 6 Mb/s basic rate for setup through encrypted identification. During play it requests HT20 MCS 6 for short commands and HT20 MCS 2 for frames over 1,500 bytes, including full stereo periods. The driver may choose a different rate. The time when Linux reports an acknowledgment does not establish when the frame went over the air.

On most `iwlwifi` cards advertising station creation and AP-side U-APSD (unscheduled automatic power save delivery), Xax creates a station for each admitted controller on the Xbox AP. The controlled port stays closed and Xax keeps the keys in userspace. Xax queues Identify during Hello. The next [controller poll releases queued data](https://codebrowser.dev/linux/linux/net/mac80211/sta_info.c.html#2243), and Linux supplies empty replies. Xax leaves the rate to the driver because the [power-save queue](https://codebrowser.dev/linux/linux/net/mac80211/tx.c.html#511) stores a timestamp in the [same space as the injection rates](https://codebrowser.dev/linux/linux/include/net/mac80211.h.html#1260).

On Intel PCI `8086:43f0` with `iwlwifi`, Xax answers controller polls directly from the start and leaves rate selection to the driver during setup and play. This applies to pairing and saved connections in shared and dedicated mode. In a [shared channel 161 trial](TEST.md#killer-ax1650s-shared-mode), switching only after a stall failed. Starting with host replies worked. The initial pairing reply still goes through the AP.

The adapter used traffic ID 0. The successful MT7922 test used traffic ID 6 for commands, kept empty replies at 0 and bypassed software queueing on Xax's monitor socket. These changes were tested together. The managed station retains its normal queues.

If Linux is busy or the submission confirmation is lost, Xax waits for that controller to repeat its request. Other players can keep sending input. An unconfirmed reply does not use a pairing attempt or delay the idle channel scan. A radio going offline still triggers adapter recovery.

On adaptive cards in dedicated, connected shared and disconnected shared modes, a definite refusal of another controller’s probe or association reply leaves the active player connected. Xax removes an unused new station and preserves the original deadline for repeated requests. When Linux refuses a queued data frame during multiplayer use, Xax retires the affected link. A radio error, uncertain station ownership or failed cleanup still stops the session.

If a second controller needs a new U-APSD station while another link is encrypted, Xax waits for the kernel acknowledgment on a separate socket. Input processing continues. Xax checks permission and the delivery setting again before replying. A cancelled or expired request releases any newly confirmed station.

If Linux explicitly reports that the first encryption reply went unacknowledged, Xax retries that reply once during protected discovery. A matched positive acknowledgment, a second submitted reply or a fresh protected controller packet suppresses the retry. Xax keeps the key, the identification deadline and any commands still in the queue. Controllers still need to complete protected discovery before Linux receives input.

On some gamepads, Pause disconnects the controller and Identify goes unanswered while the controller is active. Xax keeps the primary gamepad active when it authenticates with a Microsoft credential using GIP v2 and advertises extended commands in both directions. Xax sends an encrypted [Get Capabilities](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/817c9a60-4630-4c1e-a202-fc27180f7195) request and waits for a successful reply before sending START. A timeout retries only the pending request. If a controller replies with a defined error status, Xax reports that reason when the retry budget expires.

After START, either a valid main report or a complete encrypted [status message](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/aa802f5f-3df0-410d-b7af-1be1f56ab030) reporting full power on the primary endpoint can register the pad. The driver accepts [legacy one-byte status](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/3c3144e8-ac6d-480d-9e36-cdfdb846358d) and extended status with optional event records. While waiting for confirmation after Get Capabilities, Xax buffers up to 32 Guide, overflow Share and separate paddle updates and delivers them in arrival order when the pad registers. If the buffer fills, Xax removes an older update whose control already has a more recent state in the buffer. These updates alone cannot confirm START or count as a main report. Gamepads that use encrypted Identify can also confirm START at rest.

The advertised input length is a maximum. The standard controls and [advertised extensions](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/63540e4e-5884-4fd0-96e4-b85657d733b7) must fit in each report. [Custom vendor data](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-gipusb/d675ce48-fe41-4ea2-ab28-1838404941af) can vary in length from the first report onward. Xax locates the 18-byte Share map from the end of the received main or overflow report, accounting for the optional timestamp on the main report. A DLI-only gamepad can send shorter reports without a complete timestamp. Original Elite reports and inline Elite paddle reports with Share retain their fixed layouts.

GIP v1 gamepads normally start encrypted discovery with Pause and Identify. Each of the three normal retries sends Pause, START and Identify. On host-managed Wi-Fi, Xax tries one final Pause and Identify if no protected metadata arrived and a fresh controller poll found the queue empty after the last retry. Xax waits for verified metadata before sending START again. This gives a controller that answers only while idle another chance if it missed the initial request.

If the controller keeps polling without answering, this fallback adds one 500 ms response window. The two-second wireless silence limit still applies. Any protected metadata fragment or rejected descriptor disables the fallback for that attempt. Direct USB, driver-managed U-APSD, GIP v2 and accessory endpoints retain their existing behavior.

Xax acknowledges single-packet system messages from the authenticated primary gamepad when requested, including before the first input report. This includes the periodic `0x1f` messages observed on Series firmware 5.9.2709.0. Xax also acknowledges these requests while waiting for Get Capabilities. They cannot satisfy that query, confirm START or count as input. Only tests measuring actual input require stick movement.

On the slim receiver (`045e:02fe` with `mt76x2u`), Xax also accepts a failed TX report with exactly four trailing zero bytes on the otherwise exact encryption reply. With an original Elite (`045e:02e3`, GIP v1), Xax checks whether the first Pause and both Identify submissions already left the queue when the miss arrives. If the queue is empty, Xax has received no protected data and Linux accepted the encryption reply retry, Xax queues a fresh Pause and Identify sequence for the next polls. This applies only to the initial metadata request.

The [optional Elite Series 1 timing test](TEST.md#slim-receiver-timing-test) can leave the first poll after reply submission free of protected commands. Normal timing stays in effect by default.

If a controller repeats its association request before its first poll or Hello, Xax can answer again without restarting authentication. Four seconds of silence before discovery releases that controller’s slot. On cards with pre-Hello recovery, sustained polls without setup data from a saved controller can trigger a reconnect request at the 60-second setup deadline. A controller already exchanging metadata or waiting for approval keeps its existing deadline.

The disconnect message distinguishes an association reply with no polls, polls without Hello, and setup data without a valid Hello. After Hello, an adaptive card reports whether Xax submitted Identify before initial metadata timed out. A submission only means Linux accepted the frame. Silence alone cannot establish that a rate failed.

The queue holds up to 16 outgoing messages per controller. Control commands can reclaim space from audio. If accessory controls fill a protected play queue, Xax drops the largest accessory backlog and waits for that endpoint to announce itself again. An explicit unsupported write on an accessory also stops just that endpoint. A full primary control queue retires only its own connection. A device-wide radio failure can still interrupt every player. An unanswered Identify can use one extra wake window. A matching cleartext delivery acknowledgment or a primary metadata response cancels the queued retry. Battery and input reports leave the retry intact. Each protected copy gets a distinct CCMP packet number. Duplicate polls cannot advance the queue. Xax filters duplicate setup frames and processes input immediately after authentication and replay checks. A temporarily busy socket defers the pending command to the next poll while still delivering input.

An idle gamepad with an active headset can wake just once per 8 ms playback period. When both are waiting, Xax sends the complete 48 kHz stereo message first and the primary gamepad’s motor update second in one protected frame. The controller’s idle timer refresh can also follow a complete mono or stereo period in the same frame. This applies to Xbox receivers and computer Wi-Fi cards, including driver-managed U-APSD. Direct USB uses the receiver firmware’s separate audio and command queues.

When one controller plays stereo and the other is an original Xbox One (`045e:02d1`) without accessories, automatic Wi-Fi timing can combine redundant rumble refreshes. Both controllers must use host-managed delivery. A generic card first needs measured stereo congestion. This also works on monitored separate channels that support stereo recovery.

For continuous 80–200 ms pulses, Xax can keep just the newest extension of the same four motor levels after a successful write. It tries to send the renewal on the first available wake with 48 ms or less left on the previous pulse. The duration shrinks to the remaining time, rounded up to a 10 ms motor tick. Changes in strength, stops, short taps, delayed or repeated patterns, other queued commands and wakes advertising more data bypass the wait. Xax never queues input behind a refresh.

A headset waiting for format confirmation can repeat its selected format once between normal attempts. This requires a fresh, otherwise empty host-managed poll at least 500 ms into the attempt. It sends no extra Pause and keeps the original four-second limit. A new round retires unsent format commands for that endpoint. If the headset times out, a new Hello can start discovery again without resetting the pad.

After a missed wake, the third stereo period can arrive just before the next poll. Xax normally keeps up to three periods from one stereo stream for up to 24 ms. [Adaptive Wi-Fi stereo](#adaptive-wi-fi-stereo) can use a longer queue when transmission reports confirm that the card can help drain it. Control acknowledgments and setup traffic stay separate and can displace older periods. A newer rumble command replaces pending motor levels, expired pulses are discarded and motor stops remain valid.

With multiple controllers on one channel and host-managed wake recovery, Xax gives waiting commands priority and normally keeps the newest speaker period per endpoint. Two fresh periods can survive a wake less than 16 ms after the last one if the queue contains only that stream and no other player is setting up. This accommodates microphone timing jitter without sending a burst after a long gap.

On cards with direct replies, a saved controller starting discovery or retrying authentication can reserve up to 64 ms free of competing speaker traffic, at most once per 500 ms. One captured Series exchange from Hello to the metadata terminator took 48.6 ms. During play, a missed idle poll can also cost one 8 ms period at most once per 250 ms if playback has fallen behind. These pauses can be audible. The [MT7922 stereo path](#stereo-on-the-mt7922) skips these reservations while the faster rate is active.

Xax can acknowledge a metadata or authentication fragment in the same wake window, even if another message precedes it. A new Identify request replaces unsent copies from the previous request. After encryption, this includes the associated Pause and Start commands. A late first fragment cancels that sequence. If a transfer restarts while the transmit queue is busy, Xax drops obsolete partial acknowledgments and preserves completed acknowledgments for other messages.

When a primary metadata or authentication transfer stops advancing for 32 ms after an acknowledgment, Xax can use an otherwise idle poll to repeat that acknowledgment. This uses one of the eight retries for the current offset. Only a fresh host-managed poll with an empty queue qualifies. A controller that sent every byte still has to send the matching end-of-message fragment. For example, a timeout at `186/186` means Xax received all 186 bytes but never received a valid terminator.

When Wi-Fi and Xbox Wireless use different channels on one radio, controller polls can arrive in bursts. On an Intel `8086:43f0` sharing channels 149 and 1, 8 ms polls had gaps of about 56 ms. After a gap of at least 32 ms, Xax favors the first 12 ms of the next burst for commands that need a response. These include the final acknowledgment of a fragmented setup message, short security requests, the host transfer terminator, Security Complete, encrypted Identify and Get Capabilities. This leaves time to hear the controller's reply. Each controller has its own timing. If polls continue without a gap, the first wake at least 100 ms after the burst started can send the queued command. The normal setup deadlines still apply.

If initial metadata times out or authentication fails, Xax asks only the affected saved controller to associate again. The service log reports byte counts for stalled transfers and the expected reply for a security timeout. An invalid security response ends that exchange. The controller must complete a fresh handshake and pass the usual credential checks. These diagnostics contain no packet contents or keys.

The original Xbox One controller (`045e:02d1`) acknowledges transport delivery separately from its security response. During a cold start on channel 11, one Hello response arrived 2.13 seconds after the first transport acknowledgment. Another exchange stalled after 743 of 825 certificate bytes. Xax keeps partial security messages until the existing four-second stage deadline and spaces the eight cumulative acknowledgment retries further apart if the offset stops advancing. Progress restores the normal 100 ms retry interval. The deadline stays fixed.

The shared GIP sender also uses that four-second deadline for short, unfragmented authentication requests to the primary controller. On a missing delivery acknowledgment, it schedules up to eight retries at approximately 0.1, 0.2, 0.3, 0.5, 0.9, 1.7, 2.5 and 3.3 seconds. A late acknowledgment cancels the pending retry. The controller must still complete authentication. This applies to both Linux Wi-Fi and direct USB. Outgoing fragments and accessory commands keep their existing timers.

On `045e:02d1`, START enables gamepad reports before authentication. Moving a stick at power-on can use almost every wake window for input, delaying the security replies. Once the controller acknowledges START, Xax pauses reporting before sending the host Hello. A 14-byte primary report can still signal START if the active status was lost. Xax discards that report. If those reports continue during an authentication retry on Linux Wi-Fi, Xax can repeat Pause once per association when the command queue is empty. Pending acknowledgments take priority. The normal encrypted discovery sequence enables input only after credential and metadata verification.

Identical pending authentication messages share one queue entry. A valid transport acknowledgment can advance the sender and deliver the next fragment in the same window. A security response can also retire an obsolete retry before it consumes that window. The controller uses identical acknowledgment payloads for several authentication steps. Xax remembers the sequence of each accepted reply for the current exchange so a delayed duplicate cannot advance a later step. An out-of-phase response leaves the sequence available for the expected reply.

On the original adapter (`045e:02e6`) on channel 11, one controller running firmware 1.1.279.2 took 3.17 seconds at rest and 18.41 seconds with continuous stick movement, including three security timeouts. With reporting paused during authentication, the first moving-stick trial took 5.07 seconds. After installation, two controllers tested in succession with stick movement took 3.18 and 3.21 seconds. All three patched runs succeeded on the first association. Each measurement runs from the first association to the first encrypted input report.

### Adaptive Wi-Fi stereo

The jack needs one 48 kHz stereo period every 8 ms. On ordinary Wi-Fi cards with host-managed delivery and adaptive timing enabled, Xax starts with normal controller wakes, the existing transmit rate and a three-period limit. It never waits for the queue to fill. USB receivers, driver-managed U-APSD and fixed timing sessions keep their existing schedules.

On a [monitored separate channel](#separate-channel-selection-at-startup), Xax can also use stereo acknowledgments on cards with fixed controller setup policies. The link must use host-managed delivery and the card must support wake recovery. On Intel `8086:43f0` Xax still answers polls itself and leaves rate selection to the driver. Single-channel operation on this Intel card is unchanged. In a [Killer AX1650s comparison](TEST.md#killer-ax1650s-stereo-recovery) with Wi-Fi on 149 and the controller on 36, local skips fell from 6.27% to zero at essentially the same input rate. Heavy downloads can still leave the controller without a wake for longer than the 96 ms recovery limit.

Xax matches a local TX status to one pending stereo frame using the controller, sequence, frame length and submission time. It ignores duplicate reports and reports at least 40 ms old. After four consecutive successes, a generic card can cover one missed wake. If the last real wake sent audio, Xax checks for a waiting period 12 ms after that submission. The opportunity expires at 16 ms and cannot renew itself. A real wake takes priority. Setup, a pending command, expired audio, an outstanding transmission or a missing recent acknowledgment cancels the extra send.

Sustained recovery on a generic card also requires at least two signs of congestion in the last 32 successful reports. These include replaced periods, multiple waiting periods, or a delayed completion with audio waiting. A slow report on an empty, uninterrupted stream is harmless.

During sustained recovery Xax can retain up to 12 periods for up to 96 ms on that endpoint. Extra capacity can increase latency during a stall. A success within 16 ms can release one waiting period if the controller was heard within 72 ms and the driver has no outstanding stereo transmission. For a single waiting period Xax normally allows 8 ms between submissions, or 6 ms under pressure. A backlog can drain sooner. While another pad joins, extra submissions stay at least 12 ms apart. If feedback arrives early, Xax sets a timer to recheck the queue at the next opportunity. Real wakes retain priority for controls. A missed acknowledgment cancels the extra send opportunity. On generic cards a second failure before four more successes requires the link to qualify again.

After 32 clean completions and an empty queue, a generic card goes back to its original schedule. Missing wakes keep recovery active while it is helping. Without matching successes for 96 ms the normal limit applies again. If the driver provides no usable TX reports, only real wakes can send audio.

During sustained recovery with one stereo stream and multiple host-managed gamepads, Xax can test whether queuing a second audio packet in the card delays another player's input. Automatic timing first measures a second of continuous playback. The test needs at least 120 matched successes, eight opportunities to send a second packet and another gamepad with both frequent reports and repeated gaps of at least 16 ms. Idle pads and consistently slower input alone do not trigger it.

The same comparison is available on separate channels when Xax has approved and is monitoring the second channel for audio. It runs only on cards with adaptive host timing and no stereo rate preset. Setup, pairing, driver-managed queues, fixed timing, other split sessions and USB receivers keep their existing schedules.

During the trial Xax can briefly hold one fresh stereo period on a controller wake. It sends the period when the preceding transmission completes, with a fallback scheduled 2 ms after the wake. Negative feedback releases the period immediately and ends the trial. A new wake can send it sooner. The fallback only covers that same period and cannot retry a rejected write. Controls, rumble, a backlog and polls or input reports with More Data set keep their usual priority.

Xax measures input at delivery and discards incomplete samples. To keep the change, an affected pad must deliver at least 10% more reports with fewer long gaps each second. Xax checks every other active pad against its own report rate and longest gap, including pads too slow to start a trial. It also checks audio skips, failed and late acknowledgments, throughput and average completion time including the wait in Xax. Missing feedback, worse delivery, a change in active players or loss of the input benefit ends the trial. Xax waits 30 seconds before trying again on that stream. It saves no result and changes no radio settings, playback deadlines or audio format.

When Xax replaces several adjacent unsent stereo periods, it makes **one 2 ms crossfade** from the beginning of the first skipped period into the next period it sends. A period less than 8 ms past its deadline can also supply that transition. Xax never transmits an expired packet. A control message or a different endpoint breaks the chain. The number of samples, playback clock and skip counts stay the same. This can soften a click but cannot restore sound lost after transmission.

On cards with direct reply support, Xax can space optional replies to other idle gamepads by 28 ms during assisted stereo playback and 52 ms under sustained pressure. A poll indicating queued data bypasses that spacing. This does not change the handling of stick reports or pending commands.

A motor write temporarily removes the Xbox One's direct entry. Answering every stick report over the slower path can crowd out stereo. During that handoff Xax uses its ordinary 62 ms spacing for optional replies to primary gamepad reports, measured from the last motor write or empty reply. It still delivers the reports immediately. A real command, queued input or the return of the direct entry ends that restriction. See the [rumble and stereo comparison](TEST.md#xbox-one-rumble-during-series-stereo).

Use `xax status SLOT` or `xax status --json` to compare local drops with matched stereo acknowledgments, reported failures and periods sent between wakes. A driver can omit or delay reports. These counters cannot establish what the listener heard.

For comparisons with the automatic shared service, use the same `--auto --share` settings, channel and network connection. With Ethernet connected and Wi-Fi disconnected, a manual `--share --saved` run leaves [background scans](#background-scans-during-play) enabled. Check for controller joins and compare the same amount of stick activity.

### Stereo on the MT7922

Xax keeps the headset at 48 kHz stereo. On an MT7922 with `mt7921e`, a USB observer measured 6 Mb/s for stereo despite Xax requesting HT MCS 2. On Linux 7.3.10 the [driver uses the interface entry](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt792x_core.c#L180-L195) when Xax manages a controller without a Linux station entry. The [transmit descriptor](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt76_connac_mac.c#L459-L461) leaves the unicast data rate to the radio.

For [MT7922 PCI devices](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt7921/pci.c#L20-L27) advertising a private control protocol and 24 Mb/s on the current band, Xax marks stereo and chat playback packets with a local protocol in the packet socket address. [mac80211](https://github.com/gregkh/linux/blob/v7.3.10/net/mac80211/tx.c#L534-L544) then requests the [basic rate of the private Xbox AP](https://github.com/gregkh/linux/blob/v7.3.10/drivers/net/wireless/mediatek/mt76/mt76_connac_mac.c#L319-L324). Xax sets that rate to 24 Mb/s during playback. A saved controller joining leaves an established 48 kHz stereo stream at 24 Mb/s. Pairing, setup with only chat playback and stopping the last eligible stream restore 6 Mb/s. The protected bytes and internet connection's rate settings stay unchanged.

The tested 24 Mb/s path has a known shortage of headset wake windows, so it can start assisted playback after the first successful report. Stereo keeps its radio retries while other players join. Xax spaces optional empty replies on the slower setup path by at least 24 ms. The slower fallback can still request a single attempt for standalone playback during competing setup.

With one controller on a single channel and the MT7922 playback rate active, Xax limits how much stereo audio it sends while waiting for reports. After a successful acknowledgment, three unconfirmed sends in the last 40 ms can hold the next period in Xax. If no acknowledgment matches for 40 ms, two unconfirmed sends in the last 28 ms are enough. A matching report frees a slot immediately. Old reports still expire at 40 ms, so more packets can be outstanding in the driver. After two seconds without a matching success, ordinary controller wakes resume unrestricted delivery.

This keeps more of a backlog where Xax can replace stale audio. Under sustained congestion that can increase local skips even as more packets finish on time. The rule adds no buffering or playback delay target. It leaves controls, multiple controllers, separate-channel sessions and cards using the driver's normal rates on their existing schedules.

When a stereo headset and a saved original Xbox One share the same 5 GHz channel on the `14c3:0616` MT7922 with automatic timing, Xax can reduce the number of stereo packets waiting inside the card. Both controllers must have finished setup, and the Xbox One must have delivered input. The limit applies while the Xbox One has a direct reply entry and during its temporary removal for rumble. After four consecutive stereo acknowledgments, Xax leaves the next period in its existing queue while one transmission is outstanding. A matching completion can release it immediately. A failed acknowledgment or 16 ms without a matching success restores the usual scheduling on controller wakes. Commands, audio format and playback deadlines stay unchanged.

With Wi-Fi and Xbox Wireless on separate 5 GHz channels, Xax keeps the second stereo transmission available on a controller wake. A [two-controller playback test](TEST.md#mt7922-xbox-one-reconnect-and-series-headset) saw repeated audio skips and controller timeouts with the tighter limit. Direct replies stay disabled on separate channels.

On `mt7921e` devices `14c3:0616` and `14c3:7922`, Xax can adjust the 24 Mb/s rate for one stereo stream on 5 GHz when no controller is joining. The card must advertise the requested rate.

- With **one controller**, Xax can try **18 Mb/s** after an isolated reported failure followed by at least 32 successes, with no recent local skips and no delay on the latest completion. At this rate a wake arriving within 1.5 ms of a timer-assisted send can leave the next stereo period queued while that send is still outstanding. Controls retain priority. A local skip, sustained backlog or a second controller ends this fallback.
- Xax can try **36 Mb/s** with a recent signal of at least −64 dBm, 64 consecutive successes, sustained pressure and at least four separate skip events in the last 128 successful reports. With the two-controller limit above, two skips can qualify if the headset link has 128 consecutive successes and a recent signal of at least −56 dBm. A deep queue alone cannot raise the rate. Xax returns to 24 Mb/s when the pressure and recent skips clear or the signal disappears or falls to −70 dBm.

Both adjustments stop if feedback stalls or the card reports two failures in 32 transmissions or three in 128. After backing off for poor delivery Xax normally waits eight seconds before another attempt. If the driver refuses an optional rate, Xax requests 24 Mb/s again and stops trying optional rates for that stream. The sample format and queue deadlines stay the same. Other cards keep their existing rate selection.

During a monitored 5 GHz session on separate channels, Xax can retry **36 Mb/s once** during that wait. This requires two saved host-managed gamepads, automatic timing and one stereo stream. Xax must have backed off after reported failures on a busy link with a signal of −56 dBm or better. The other pad must be sending frequent input with repeated gaps of at least 16 ms. Idle input and a steady slower report rate do not qualify.

At 24 Mb/s the headset must recover to 128 consecutive successes, still show pressure and have at least two distinct audio skip events in the last 32 successes. The signal must again be at least −56 dBm. During the retry Xax returns to 24 Mb/s on a negative or missing transmission report, two new skip events in 128 successes, loss of signal, a signal below −60 dBm or a break in active input. Both stereo slots stay available. This retry leaves voice queue settings, radio retries, the 48 kHz stereo format and playback deadlines unchanged. See the [149 + 44 measurements](TEST.md#separate-channel-stereo-timing).

On the tested `14c3:0616` with `mt7921e`, Xax can adjust the Xbox interface's voice queue when a single controller with a host-managed headset shares a 5 GHz channel with the PC. The card must advertise 24, 36 and 54 Mb/s. Xax checks 250 periods at a time and requires all three conditions before changing the queue.

- At least 10% of the periods were skipped locally.
- At least 4% were submitted without a timely acknowledgment.
- At least half received a timely acknowledgment, so there is enough feedback to compare.

Xax then tries one packet per transmit opportunity and a wider contention window. This gives the controller more chances to send microphone and input packets. The PC's station settings stay unchanged. The controller still competes for airtime.

Xax compares the next 500 periods with the preceding 250. It keeps the change only if local skips or timely acknowledgments improve and neither gets worse by more than two percentage points. It restores the usual settings if the trial fails, timely acknowledgments fall below half in a later window, the stream ends or a second controller joins. If the driver rejects the request, Xax attempts to restore the defaults and stops adjusting that queue for the life of the interface.

While the adjustment is active, Xax can step up from 36 to **54 Mb/s** after 128 consecutive successful reports, at least two skip events in the last 32 successes, sustained pressure and a recent signal of −56 dBm or better. A single matched failure, a signal below −60 dBm or loss of the queue adjustment ends this rate.

Xax can hold an existing faster rate during a brief gap while the queue adjustment is active. This requires four consecutive successes, a signal of −64 dBm or better and a gap shorter than 96 ms. The stricter signal limit for 54 Mb/s still applies. The 40 ms limit for matching a packet's own report stays the same. A gap alone cannot start a faster rate.

On that same adjusted queue, a strong 54 Mb/s link that loses feedback for 96 to less than 300 ms can qualify for one earlier retry. Xax first returns to 24 Mb/s. It requires 128 fresh consecutive successes, a signal of −56 dBm or better, sustained pressure and continuing skips before trying the higher rates again. A missed acknowledgment, weak or missing signal, loss of the queue adjustment or another stall during the original cooldown keeps the full wait. This changes no packet deadline.

On the same `14c3:0616` shared 5 GHz configuration, Xax can also recover from reported failures at 36 or 54 Mb/s. This works with either voice queue setting. If the link was busy with a signal of −56 dBm or better when Xax fell back to 24 Mb/s, Xax can retry **36 Mb/s once** during the eight-second wait. It first needs 128 consecutive positive reports, continuing pressure, at least four skip events in those 128 reports with two in the last 32, and a signal of −56 dBm or better.

During this retry, a single negative report, 40 ms without a matching success, a missing signal or a drop below −60 dBm returns playback to 24 Mb/s. The same applies if another controller joins. Xax keeps 54 Mb/s off for the rest of the wait. The retry changes only the requested rate. It leaves the input schedule, audio format, queue size and packet deadlines unchanged.

On shared channel 161 with a Series X|S controller, the observer confirmed 24 Mb/s. The installed build skipped 314 of 4,210 periods (7.5%) with no reconnect during the check. An earlier run at 6 Mb/s skipped 12,165 of 35,570 (34.2%). These samples cover different lengths of time and radio conditions. Playback improved but still crackled.

The headset needs one period every 8 ms. In a separate five-second sample at 24 Mb/s, Xax submitted 563 periods and the driver reported 563 acknowledgments. Xax still skipped 53 periods. For 527 matched first transmissions, the median time from submission to the CTS preceding the stereo frame was 5.75 ms. The 90th percentile was 13.64 ms. Early experiments that sent on every acknowledgment or delayed transmission for the next headset cycle did not consistently reduce skips.

The original Xbox receiver gave clear playback with the same controller and jack, including a run of 11,097 consecutive submissions without a local drop.

## Build and check the radio

For a new chip, choose **Diagnostics → Run diagnostics…** in the Xax tray or start **`xax wifi diagnose`** in a terminal. It guides you through the applicable tests, compares supported alternatives when a step fails and saves a report for [offline replay](TEST.md#guided-wi-fi-diagnostics). The individual commands below remain useful for checking one step.

From the Xax checkout, use the existing [build prerequisites](README.md#manual-dependency-installation). When NetworkManager is running, the optional computer-card mode uses `nmcli` to reserve the temporary AP. The USB service uses the dongle’s own radio. The following commands explicitly select a computer card.

```sh
cargo build --locked --release
./target/release/xax wifi probe INTERFACE --dedicated
./target/release/xax wifi report INTERFACE
sudo ./target/release/xax wifi test-radio INTERFACE --dedicated
```

Replace `INTERFACE` with your managed Wi-Fi interface. The read-only probe checks driver capabilities and permitted channels. The active test starts a temporary AP and monitor, transmits closed-pairing beacons for one second, checks the channel and AP address, then releases the interfaces. It does not pair a controller. Start with an idle radio and keep another way to access the machine during testing.

`wifi report` prints one JSON object without scanning or changing the radio. You can share this output when reporting compatibility. It includes the driver, PCI or USB model IDs, Xax version, numeric kernel and firmware versions when available, and monitor support. Unavailable identifiers or versions appear as `null`. The report omits interface names, network names, addresses, serial numbers, profiles and packet contents.

- `basic_6mbps` shows whether each band lists 6 Mb/s. `basic_rates_writable` shows whether Linux [lists basic rates among the settings the driver can change](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#3129). A missing list gives `null`. Neither field measures the rate over the air.
- `monitor_tx_warning` flags known driver limitations. For example, [upstream brcmfmac](https://codebrowser.dev/linux/linux/drivers/net/wireless/broadcom/brcm80211/brcmfmac/core.c.html#743) discards transmitted monitor frames while returning success. A missing warning leaves delivery unverified.
- `ap_uapsd` and `new_station` describe the two capabilities needed for driver-managed replies. `controller_uapsd` describes the initial delivery policy. `adaptive_setup` describes automatic delivery comparisons.
- `adaptation.pre_hello_recovery` permits a reconnect request at the setup deadline and a driver queue trial after both host rate policies stall. The trial also requires `ap_uapsd` and `new_station`.
- `host_managed_timing_recovery` indicates support for measuring and adjusting host-managed empty replies. `adaptation` also lists permissions for role, channel, station state, pairing, delivery, learning and timing. The current connection, user options and live capabilities can limit them further. `dedicated_go` describes the advertised Wi-Fi Direct role on an idle card.

The report lists permitted channels, beacon interval restrictions and the first blocking reason for each role. The shared roles assume a station slot and apply the station's radio mask across candidate channels. The active link, current interface usage and controller delivery still need separate checks. A successful report means Xax could read the advertised capabilities, even if no role is usable.

When Linux reports multiple physical radios under one Wi-Fi device, Xax checks each channel against both the device-wide limits and the radio covering that frequency. Shared mode respects the station's radio mask. Channels with missing or ambiguous radio assignments are excluded. The probe lists the channels left for the selected mode. An interface can still occupy a slot while disconnected if its administrative `UP` flag is set. The probe warns about this without changing the flag.

On generic cards, startup reports the interface role and the sources available for transmit status. If a controller disconnects during setup, the log gives the last observed stage and the number of QoS polls. An association reply with zero polls and no setup data means Xax saw no controller traffic of either kind after submitting the reply. Polls alone show that the receive path works for those frames. Only a live controller test can confirm delivery, authentication and encrypted input.

For a failed generic-card setup command, Xax also logs the kernel's extended error message and attribute number or byte offset when supplied. This diagnostic ends before play. Review service logs before sharing them. The JSON report excludes kernel messages.

The [udev rules](packaging/80-xax.rules) mark temporary Wi-Fi interfaces named `xax<radio number>ap` as unmanaged when they appear. Xax checks why NetworkManager considers the AP unmanaged. While udev is initializing it, this state can be temporary. For a conventional AP without the rule, Xax requests a runtime reservation and checks it before starting beacons. NetworkManager may omit a Wi-Fi Direct group owner from its device list. With NetworkManager running, Xax verifies the udev reservation against the wireless interface name and kernel index before using that role. Install the current rules before testing from a checkout. The parent station stays managed during sharing. Only dedicated sessions can pause management of a disconnected station.

Xax does not edit saved networks, routing or the regulatory domain. The kernel owns the temporary interfaces through the creating socket and removes them when it closes. No DHCP server, bridging, internet sharing to controllers or ordinary Wi-Fi client admission is configured.

## Reconnect a controller already paired through Xax

If this computer has one saved Xax adapter profile, run the following with the Wi-Fi radio idle. Unplug the adapter to start the card.

```sh
sudo ./target/release/xax wifi run INTERFACE --dedicated --saved
```

Power on a controller normally. Look for `input ready` or a connected slot in `xax status` before turning on a second controller. To test input delivery, move a stick and check for `first input report delivered`. Leave the pairing buttons alone. This mode presents the unplugged adapter's radio address on the temporary AP. It checks the existing device identity through the usual controller authentication process. The saved profile contains identity fingerprints and device preferences. Xax negotiates a fresh link key on each connection.

The profile is read-only. Pairing and changes to saved settings are disabled. A [Chatpad decision](README.md#uncertified-devices) for a user-approved controller applies only to this connection. Use the notification or the commands shown by `xax status --port wifi:INTERFACE`. To save a permanent choice, use the automatic service or the original adapter. Xax refuses to choose between multiple nonempty profiles, excludes this radio's native profile, and checks for USB receivers both at startup and during use. Plug the adapter back in to give it priority. A controller associated with the AP still needs to complete authentication, encryption and input delivery.

### Reduce background scans on an idle radio

In dedicated mode, the service, `wifi run INTERFACE --auto --dedicated` and `wifi run INTERFACE --dedicated --saved` with dongle priority pause NetworkManager automatically while the disconnected card serves controllers. This also prevents automatic Wi-Fi reconnection, even while waiting for a controller. Xax pauses management before creating the Xbox interfaces. It leaves the management setting unchanged on unmanaged stations and on versions that cannot clear a temporary override.

A disconnected, unmanaged station can still occupy a radio slot. On a dedicated card using automatic setup, Xax can temporarily bring it down before starting the Xbox AP. Xax restores the up flag only if it changed it and the same interface is still idle and unmanaged. This happens before releasing the NetworkManager pause. The service also records the interface and radio indices for crash cleanup. A station that began down stays down.

For other dedicated sessions, add `--pause-nm` to require a managed, disconnected station and version 1.58 or newer of both tools. It cannot be combined with `--share`. For example, to ignore dongle arrivals and require paused scans, run

```sh
sudo ./target/release/xax wifi run INTERFACE --wifi-only --pause-nm --saved
```

Stop with Ctrl-C. Xax clears the runtime override on handoff, errors and normal shutdown, including SIGTERM and SIGHUP. The installed service also checks for an interrupted pause after a crash. It checks the interface name, interface and radio indices, and unmanaged state before clearing the override. If a foreground run was killed with SIGKILL or reported a cleanup error, verify that the same station is still unmanaged because of the test before running `sudo nmcli device set INTERFACE managed reset`.

## Pair and check input

Disconnect the Xbox dongle for this test. Pairing can replace a controller's previous wireless association. Use the following command for a fresh card profile. If you already have a populated profile, follow the [automatic profile procedure](TEST.md#fresh-pairing-without-a-dongle) to avoid creating a second populated profile.

```sh
sudo ./target/release/xax wifi run INTERFACE --pair
```

Open pairing with the controller off. Turn it on normally, then hold its pairing button until the light flashes rapidly. If it remembers this receiver, its power-on request can give Xax a head start. `Prepared a directed reply` means the card is ready for sync. You can also press sync without the message.

**If Xax prints `Controller address learned`, leave the session running.** Immediately switch the same pad off and back on, then hold sync again until rapid flashing. On the tested Xbox One controller, briefly removing and reinserting one battery during the first rapid flash worked. Pressing sync again while it was still searching failed. Finish the restart and sync within the original 60-second window. If the window expires, run `xax pair --wait` again.

**If the prompt changes to `Hold sync again on the same controller`, leave the pad on.** Turn it on only if needed. Hold sync until the light flashes rapidly. The tray and terminal show how much time remains.

Look for association, encryption, verified metadata or gamepad capabilities, and a connected slot. To check input delivery, move a stick and confirm that the corresponding event device responds. Press Ctrl-C to stop the driver. Omit `--pair` on subsequent runs for an already bonded controller. The radio has a stable local Xbox address derived from its permanent MAC and uses a separate bond file per address.

In another terminal, use the same binary and specify the manual session’s Wi-Fi port explicitly.

```sh
./target/release/xax status --port wifi:INTERFACE --watch
./target/release/xax status 1 --port wifi:INTERFACE --json
./target/release/xax pair --wait --port wifi:INTERFACE
./target/release/xax pair --stop --port wifi:INTERFACE
```

Xax normally sends the first reply through the AP. A confirmed pairing strategy can select the monitor or prepare a station on later runs. A successful submission means Linux accepted the frame. [Linux reports delivery separately](https://codebrowser.dev/linux/linux/net/mac80211/status.c.html#317). A missing acknowledgment cannot establish whether the controller left the channel, the radio lost the frame or the driver failed to report delivery.

The MT7922 and Xbox receivers use monitor feedback. On other computer cards, Xax also listens for [nl80211 delivery reports](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#20475) for pairing and encryption replies when available. Each report must match the radio, AP, controller, reply and submission cookie. Duplicate or ambiguous failures cannot spend another retry. A missing report leaves delivery unknown.

Some drivers align the payload in their monitor copies of QoS frames. On generic cards, Xax accepts a padded Identify delivery report only when radiotap declares data padding and the frame has the expected command traffic ID and exact length. Only a positive report for the current controller, sequence and Identify request can cancel its queued retry.

After an explicit failure Xax can retry immediately. On a computer card advertising 6 Mb/s on the selected band, it can request that rate through the existing monitor interface, using the same Xbox address and payload. The [driver can select the actual rate](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76_connac_mac.c.html#312). If the rate is absent or the interface rejects this option, Xax uses the AP. The read-only probe reports eligibility. It cannot establish that the radio transmits the retry.

Xax reserves the third and final reply for another request from the same controller. After a failed transmission a computer card can advertise pairing again for up to six seconds. Admission stays closed to new candidates. A missing status or a duplicate failure report cannot trigger another attempt.

A computer card advertising the 6 Mb/s rate on the selected band and [`NEW_STATION`](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#2201) can prepare a temporary station on the Xbox AP. The driver can then use its transmit path for a known destination. The entry has no key and keeps the controlled port closed. Xax never takes ownership of an existing entry. A refusal leaves ordinary replies available.

- **Before sync**, an idle card can use one directed Xbox power-on association request during the open window. Xax checks the receiver, BSSID and observed Xbox request format. It neither answers that unpaired association nor grants an invitation. Only an actual sync request selects the candidate. A different pad can still pair. A previously unknown receiver may get no advance request.
- **At the first sync**, Intel PCI `8086:43f0` with `iwlwifi` tries to prepare the requesting controller before the first AP reply if it has not already tried during this window. This works with an empty profile. It can add time to the first reply. The [guided diagnostic](TEST.md#guided-wi-fi-diagnostics) records the route and submission time and can compare the previous timing. A saved controller can still reconnect normally outside a pairing trial.
- **After two distinct negative delivery reports**, Xax can prepare the requesting pad or reuse the matching entry. Only this fallback calls for a controller restart.

If fallback preparation succeeds, Xax asks for the restart in the session log, tray and `xax pair --wait`. Cards with automatic setup and Intel `8086:43f0` also offer the retry when Linux refuses station creation. The countdown appears in `xax status --watch` and as `pairing_restart_seconds` in JSON. The pairing window shows closed because another device cannot join. The retry beacon can stay on for the rest of the original window. Advertising stops on ACK, association or the last submission. Xax removes a temporary entry on ACK, after the last failure, on cancellation or suspend, or at the original deadline. If association arrives first, Xax reuses the matching entry for U-APSD or removes it before replying on other cards. Normal credential verification and encryption still apply. After three distinct negative reports, Xax allows five seconds for a late association.

**Cards with automatic setup and Intel `8086:43f0` can retry once after an association without Hello.** After two missed replies a controller may return to a remembered receiver. Xax accepts a fresh sync from that controller while the link is still unused. If the pad keeps polling for at least two seconds and 128 polls without setup data, Xax drops just that unverified link and asks for another sync. If that unused link drops first, the same controller can still retry. Hold sync again without restarting the controller. During this step the countdown appears as `pairing_resync_seconds` in JSON. Xax waits for the request before allowing another association. A late pairing ACK or setup progress prevents this recovery. The original time limit, three-reply limit and credential checks still apply.

In [two MT7922 tests](TEST.md#mt7922-one-press-enrollment) with an empty Xax profile and a remembered receiver, the first reply got an ACK and association took **2.56 seconds**, matching the USB receiver. Automatic setup retries delayed encrypted input to 13.02 and 13.17 seconds. In the [new-address test](TEST.md#mt7922-fresh-enrollment), the pad needed a restart and another sync. Encrypted input took 7.09 seconds from the new request and 36.58 seconds overall including the restart.

**Removing a controller from Xax can leave the receiver address in the controller.** On channel 161 the pad requested association after 18.64–20.38 seconds with pairing replies and after 19.76 seconds with [all replies withheld](TEST.md#mt7922-pairing-timing). The [temporary address test](TEST.md#reproduce-the-pairing-timing-checks) excludes that fallback without deleting records. The controller itself may need pairing back to the original receiver afterwards.

If the controller never associates, the exchange stopped before authentication. Record the driver, kernel, channel, controller model, and last successful stage. Stop testing if the existing connection is affected. By default the computer card releases its temporary interfaces for suspend. See [experimental wake](#computer-wi-fi-and-suspend) for the opt-in path. Compatible original and slim dongles can run the [native wake listener](#wireless-wake).

## Shared mode without a connection

Leave Wi-Fi enabled. The service and `xax wifi run INTERFACE --share` can use a disconnected card even when Ethernet is the only internet connection. A blocked radio stays blocked.

- **Disconnected.** After NetworkManager finishes startup, Xax advertises Xbox Wireless on the card and uses [automatic channel selection](#automatic-channel-scanning) for pairing and reconnects. On generic cards with separate radios, the saved channel can select a different AP or group owner role at startup. Xax scans only the channels available to the chosen role. The station stays managed unless the [wired connection check](#background-scans-during-play) allows a temporary pause during controller use.
- **Recovering a lost connection.** If Linux reports no carrier for at least one second while NetworkManager still reports an active connection, Xax gives NetworkManager up to 32 more seconds to retry before starting an independent Xbox network. A successful connection immediately takes priority. Xax requests no scan or connection during this wait. A card that was already idle can start as usual.
- **Connecting.** Xax stops controller channel changes as NetworkManager starts activation. With an authenticated controller and a radio that supports two simultaneous channels, Xax can keep the Xbox AP and monitor running. NetworkManager’s first candidate can change before association. Xax checks the selected frequency when IP configuration starts, or after one second in Wi-Fi configuration if that comes first. Kernel channel checks continue throughout. Xax never chooses a network or pins an access point for this handoff.
- **Keeping controllers connected.** Xax checks the actual station frequency, the Xbox AP, the monitor and channel permissions. When NetworkManager finishes, Xax resumes reception checks and [passive optimization](#passive-optimization-in-shared-mode). The controller keeps its association and encryption session.
- **Connecting on a different channel.** A running Wi-Fi Direct group owner on a single radio with two independent channel contexts can keep active controllers on their existing channel. Both channels must be permitted. Xax uses only recent cached results for the [5 GHz preference](#internet-on-the-same-radio) and favors the controller channel when it is within five signal points of the strongest candidate. When the last controller leaves, Xax starts the next session on the Wi-Fi channel. On the MT7922, a live Wi-Fi handoff still requires both roles on one channel.
- **Other connections.** Xax releases the Xbox interfaces for an unsupported or unknown target, a stalled or failed activation, a radio without the required concurrency, or an idle Xbox session. It rechecks the station before restarting. A connection on an unsupported channel never authorizes independent scanning.
- **Losing Wi-Fi during play.** When the station becomes idle, Xax checks the existing Xbox AP, monitor and channel permissions. If they still allow play, Xax keeps the channel and authenticated controller links, releases temporary station settings and resumes independent operation. This transition doesn't start a scan or retune the radio. If the AP cannot stay up, Xax releases it and checks the station again.

The radio can still pause controller traffic during scans or association. If Xax must release the radio for a Wi-Fi transition, it neutralizes held controls and keeps each active Linux gamepad open for up to 60 seconds while the controller reconnects and authenticates. Existing reconnect deadlines stay unchanged, including during another switch or an incomplete handshake. An unfinished pairing request ends when the radio closes. The saved mode stays **Shared**.

The radio still needs shared-mode interface support in both phases. On the MT7922 this includes Wi-Fi Direct group owner support. Without NetworkManager, Xax detects station channel changes through Linux and cannot anticipate another manager’s connection attempts. Use `xax wifi status` to check the current session.

## Internet on the same radio

Manual commands default to shared mode. Use `--dedicated` to reserve a disconnected card. Both `--pause-nm` and `--channel N` imply dedicated mode. Use `--channel N` to override [automatic selection](#automatic-channel-scanning) on a disconnected card. With a saved profile and the adapter unplugged, use the following commands while connected to a compatible network.

```sh
./target/release/xax wifi probe INTERFACE
sudo ./target/release/xax wifi test-radio INTERFACE
sudo ./target/release/xax wifi run INTERFACE --saved
```

Xax prefers a 5 GHz Wi-Fi connection. Automatic sharing with saved controllers can [start Xbox Wireless outside the Wi-Fi block](#separate-channel-selection-at-startup). Using the same channel remains the fallback and avoids gaps while a single radio switches channels. Xax checks simultaneous station, AP and monitor support, the channel width and any required matching beacon interval. Regulatory restrictions still apply, including DFS and channels where initiating a transmission is prohibited.

**If Linux marks a 5 GHz Xbox channel as `NO_IR`**, the existing Wi-Fi connection can stay on it, but Xax cannot start a controller network there. On a single radio that supports a Wi-Fi Direct group owner and two channel contexts, Xax can automatically choose a separate permitted channel for controllers. For example, Wi-Fi can stay on channel 149 while Xbox Wireless uses channel 1. Dividing airtime can slow setup and input. Xax checks the Wi-Fi channel again when idle and returns to one channel once Linux permits it. The MT7922 needs a legal shared fallback and waits for a compatible channel.

On Wi-Fi 7, Xax can read the primary channel and width from a [single reported Multi-Link Operation (MLO) link](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#4279). Both the station and link addresses must be distinct from the Xbox address. Multiple links or missing channel details prevent sharing.

On the MT7922 with `mt7921e` ([PCI IDs 14c3:0616 and 14c3:7922](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt7921/pci.c.html#19)), Xax requires a Wi-Fi Direct group owner (P2P-GO) for sharing. The [conventional AP configuration caused reception stalls](#observed-sharing-failures) even without controllers. If the driver lacks the required group owner capabilities, Xax refuses to share the card.

On other cards, Xax can select a group owner when a conventional AP lacks the required sharing or management capabilities. It also prefers a group owner if only that role offers independent beacon intervals with two channel contexts. If the AP requires a matching beacon interval and the network uses a value other than the Xbox beacon’s 100 TU, Xax checks for a group owner with independent intervals before creating interfaces. The role must support all required management replies and coexist with the station and monitor. Both roles use the original Xbox beacon. Dedicated cards and USB receivers always use the conventional AP.

**On 2.4 GHz**, Xax tries a compatible 5 GHz access point on the same network at startup or after Wi-Fi connects during play on a supported radio. On generic cards, Xax checks permitted 5 GHz destinations even when the current radio cannot host the Xbox network. If none is available or the request fails, Xax can share on 2.4 GHz channels 1, 6 or 11 where permitted. A successful move leaves normal roaming enabled. Xax never forces a return to 2.4 GHz. A connection already on 5 GHz stays where it is.

**On 6 GHz**, sharing requires a temporary move to a compatible 5 GHz access point on the same network. Xax holds the selected access point during the session and can return to the original one when it ends.

Both moves require NetworkManager, `nmcli`, `busctl` and a running wpa_supplicant with roaming support. Xax respects profile restrictions on the access point, band and channel. The read-only probe uses cached results. Before creating the Xbox interfaces, the service and the `run` and `test-radio` commands can request one scan on the selected interface if results are missing or stale. Xax never requests that scan with controllers active.

Xax checks which roles each permitted 5 GHz channel supports before comparing signal strength. Candidates must have the same SSID bytes and compatible advertised security. On generic cards a fresh, unambiguous beacon interval can rule out an incompatible access point or identify a suitable group owner role. Xax checks the actual connection again after roaming. [Passive history](#passive-optimization-in-shared-mode) can break a close signal comparison. Without a viable destination, Xax leaves the connection alone. It never creates or edits a network profile, disables the station or changes routes.

Xax waits for authentication to finish before creating the Xbox AP. Only a successful move from 6 GHz restricts the active wpa_supplicant network to the selected 5 GHz access point for the session. If Wi-Fi settles on another compatible channel, the service checks that connection for sharing and skips another optional move during the same activation. The temporary Xbox AP uses no IP networking. Xax suppresses automatic IPv6 link-local address generation on that interface so desktop services do not advertise there.

When NetworkManager identifies the active connection and the driver reports power saving enabled, Xax pauses station power saving before starting the temporary interfaces. This can increase power use. Xax releases the temporary access point restriction and restores power saving when the session ends, including on handoff, suspend or a detected stall. The installed service also runs cleanup after a crash. A replacement card or a new connection keeps its own settings.

When closing the radio, Xax waits up to seven seconds for Linux to remove both temporary interfaces before releasing the station settings. A timeout still triggers cleanup and prevents a return roam. On normal exit, Xax requests a return to the original 6 GHz access point only if the station, connection and selected access point still match. If releasing settings fails, Xax retries once after 250 ms, checks ownership again and skips the return roam. The crash cleanup never requests a roam. If the network changes channels during play, Xax stops the controller session and checks the new channel before restarting.

NetworkManager can still list an access point after [Linux expires its scan result](https://codebrowser.dev/linux/linux/net/wireless/scan.c.html#78). Before requesting either roam, Xax checks the destination address, frequency and [scan age](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#11567) on the same interface. It requires a result under 25 seconds old and requests at most one refresh. If the original 6 GHz access point is still missing after cleanup, Xax leaves the station free to roam on its own.

Roaming can drop packets or briefly pause traffic. Keeping the same IP address does not guarantee uninterrupted access. Firmware can also refuse concurrency or stall under load. Keep an independent way to access the machine.

### Background scans during play

One radio cannot exchange controller packets while it is listening on another channel. Automatic timing adjustments can reduce gaps when replies miss a controller wake. They cannot recover packets lost during a network scan. On a computer using Wi-Fi for internet access, leave shared mode enabled so network selection and weak-signal roaming remain available. On an idle card with Ethernet providing connectivity, [dedicated mode](#reduce-background-scans-on-an-idle-radio) can pause scans and Wi-Fi auto-connect until you switch back to shared mode.

**Disconnected Wi-Fi with Ethernet.** Automatic shared mode can pause NetworkManager scans and automatic connections on the disconnected station during setup of a saved controller and while controllers remain connected. Xax requires NetworkManager and `nmcli` 1.58 or newer, an unambiguous IPv4 default route through a separate physical Ethernet device, carrier and a connected Ethernet state. After confirming that the station is unmanaged and idle, Xax can ask Linux to [end an outstanding scan](https://codebrowser.dev/linux/linux/net/wireless/nl80211.c.html#10614). A driver may decline. Xax skips that request if another network interface shares the radio besides its own AP and monitor.

The pause covers an immediate reconnect for up to five seconds. Xax releases it on wired route or carrier loss, on exit, or when controller activity has ended. To make Wi-Fi available during play, run `sudo nmcli device set INTERFACE managed reset`. To opt out for a foreground run, set `XAX_WIFI_ALLOW_SCANS=1` with `sudo env`. A transition from a connected Wi-Fi session gets priority for network reconnection. Manual `--share --saved` comparisons leave network scans alone.

**Connected Wi-Fi.** The disconnected station pause never applies to an active Wi-Fi connection. Automatic shared mode uses the following policy even when Wi-Fi is the only route to the internet.

[NetworkManager](https://github.com/NetworkManager/NetworkManager/blob/main/src/core/supplicant/nm-supplicant-config.c) can configure wpa_supplicant to look for other access points every five minutes. The [supplicant restarts the timer after scan results arrive](https://chromium.googlesource.com/chromiumos/third_party/hostap/+/refs/tags/hostap_2_11/wpa_supplicant/bgscan_simple.c). On the MT7922, scans taking about 17 seconds therefore started about 317 seconds apart. During a scan the radio can leave the controller channel briefly even when the Wi-Fi connection stays on the same access point.

When pairing opens or a controller begins setup, Xax changes only the active network’s `simple:30:-65:300` policy to `simple:30:-65:86400`. This extends the strong-signal interval to 24 hours while preserving the −65 dBm threshold and 30-second weak-signal interval. The change runs on the station watcher thread.

Opening the desktop Wi-Fi menu can trigger a [separate scan request](https://www.networkmanager.dev/docs/api/1.48/gdbus-org.freedesktop.NetworkManager.Device.Wireless.html). During automatic play on either a shared or a separate Xbox channel, Xax watches for [scan starts on the connected station](https://github.com/torvalds/linux/blob/master/net/wireless/nl80211.c#L20348). On a strong, recently active connection with the long scan interval, it can ask [wpa_supplicant to end a broad network list refresh](https://android.googlesource.com/platform/external/wpa_supplicant_8/+/master/wpa_supplicant/dbus/dbus_new_handlers.c). Xax checks the current connection, supplicant and scan state before asking. It leaves directed searches, weak or unknown signals, reconnects and other devices alone.

The first channel visit can still interrupt audio. Missing scan events, unsupported cancellation or a custom scan policy can leave a scan running. This protection never disables management of connected Wi-Fi. In a foreground run, `XAX_WIFI_ALLOW_SCANS=1` allows network list refreshes and keeps the normal periodic scan deferral. Use `xax status 1` to check the controller channel without requesting a scan.

Xax checks that the supplicant applied the new interval. On a degraded shared link, the station watcher can recheck once during play in case the connection was still starting or the default policy returned. It requires the same active connection, a matching supplicant network and the exact default setting before writing. This check never requests a scan, changes channels or pauses NetworkManager. It applies to any computer with a supported shared connection. It has no effect on a disconnected station.

Xax restores the original interval when pairing is closed and no controller remains, or when sharing ends. The service records the supplicant object for crash cleanup before applying the change. It checks the connection and current setting before restoring. A replacement connection or a different scan policy is left alone. This feature requires a NetworkManager connection and a supplicant that applies live `bgscan` updates over D-Bus. Dedicated mode, dongles, read-only diagnostics and other scan policies are unaffected.

### Shared mode results

On an MT7922, two consecutive shared runs moved from 6135 MHz to 5220 MHz (channel 44) and returned to the original access point, with the same profile and IP. Both saved controllers connected on their first attempt each time. The first run measured 118.2 and 117.3 input reports/s. In the second, encrypted input began 3.72 and 3.65 seconds after association. The controllers delivered 119.0 and 118.6 reports/s during 12 seconds of stick movement with no reconnects.

The second run measured Wi-Fi gateway pings separately for each phase. The gateway check ran outside Xax and was bound to the selected Wi-Fi station.

| Phase | Replies / sent | Mean round trip | Longest round trip |
| --- | ---: | ---: | ---: |
| Startup and roam to 5 GHz | 25 / 28 | 170 ms | 1,033 ms |
| Controller connection and play | 221 / 221 | 2.97 ms | 20.3 ms |
| Shutdown and return to 6 GHz | 31 / 33 | 143 ms | 1,062 ms |

This short test involved only local gateway traffic. It did not reproduce the sustained download workload below.

In a six-minute follow-up on the same MT7922, Xax held the selected 5 GHz access point and paused station power saving. One saved controller needed a second authentication attempt and delivered its first input 7.10 seconds after the first association. It stayed connected through two scans, including one from 301 to 318 seconds. The Wi-Fi gateway answered all 360 probes during sharing (mean 4.14 ms, maximum 121.75 ms). Shutdown restored the original 6 GHz access point, profile and power setting with the same IP address. The probes excluded both roams. This run did not test sustained downloads or isolate the effect of power saving.

On the same card, a Wi-Fi Direct group owner on channel 161 delivered encrypted input 3.83 seconds after the first association with no retries. One saved controller delivered 18,736 input reports by the 360-second sample. The gateway answered all 370 probes during sharing (mean 3.34 ms, maximum 144.66 ms). Shutdown restored the original 6 GHz access point, profile, IP address and power setting. The gateway measurements exclude both roams.

A two-controller run on the same channel received all 2,229 gateway replies in 558 seconds. Startup took 13.65 and 22.04 seconds including repeat associations. The check ended early when the idle controller's session reset. The other pad was still delivering input at the last sample. The original log could not distinguish a controller reporting inactivity from a change of identity. Xax now reports those events separately.

In a follow-up, Xax ignored delayed authentication acknowledgments and spaced empty replies from START when multiple pads shared the station. With no cached 5 GHz match, scanning and starting the shared radio took 8.30 seconds. The two pads associated 1.85 seconds apart. Both delivered encrypted input on the first try, 3.72 and 3.55 seconds after their respective associations. Over 12 seconds of stick movement they delivered 119.1 and 117.8 reports/s. All 226 gateway probes returned during sharing. Shutdown restored the original 6 GHz access point, profile, IP address and power setting. This short run did not reproduce simultaneous association or test sustained network load.

In a short MT7922 test on Fedora kernel 7.3.9, the installed service was already using a Wi-Fi Direct group owner on channel 161 with one controller connected. A 6 MiB HTTPS download bound to the Wi-Fi interface and capped at 512 KiB/s completed in 15.13 seconds. All 22 gateway probes returned, with no carrier changes. A separate nine-second read-only run of the updated guard saw 173 station packets, 7,708 monitor packets and a refreshing associated access point entry. This does not establish sustained stability or reproduce the older channel 44 failure.

Separate-channel trials on the MT7922 left the station on 6135 MHz and started the Xbox group owner on channel 1, then channel 36. Each trial received 183 of 183 gateway replies with no carrier changes. Neither trial saw a controller association within 45 seconds. The automatic split trial requires a permitted shared fallback, which rules out this 6 GHz configuration.

With the MT7922 station on 149 at 80 MHz, two startup tests selected a 20 MHz Xbox group owner on 36. A saved Series controller and its headset connected in both tests. In the second test the controller delivered 998 input reports before fallback. A 195 ms wake gap and two poor audio intervals occurred during playback. Xax restarted its group owner on 149 and the controller reconnected about six seconds later. The station stayed on 149 with no carrier change during either fallback. Separate channels still divide airtime on this radio.

A [comparison of 149 + 165 and 149 + 36](TEST.md#mt7922-channel-proximity) found nearly identical idle controller polling rates. Setup failures on both combinations prevented a sustained input comparison. Xax keeps a guard band as a tiebreaker when the other observations agree.

In a controlled reconnect on the MT7922, NetworkManager rejoined the same channel 161 access point after a disconnect. The Xbox AP and monitor kept their interface indices. One controller stayed encrypted across all 241 status samples, with no new association or authentication. Stick input paused seven times for 145–169 ms during the station scan and the start of activation. Ethernet carried internet traffic throughout. The test selected the access point for one activation and left the saved profile unchanged.

In a [follow-up with NetworkManager choosing the access point](TEST.md#mt7922-reconnect-during-activation), the updated build kept the same interfaces and encrypted controller session across 171 idle samples on channel 161. The longest observed gap between wake packets was 162 ms during a scan. Active play also exposed separate two-second controller timeouts with Wi-Fi connected throughout.

During the five-minute follow-up both interfaces passed 30 HTTPS checks each. The kernel's cached observation time for the associated access point stopped advancing about a minute after reconnect. The [beacon diagnostic](TEST.md#check-a-running-shared-session) failed twice even though station and monitor receive counts continued to rise. Check the actual data path alongside beacon freshness.

### Observed sharing failures

With a Wi-Fi Direct group owner and the station both on channel 149, a resting Series X|S lost contact about four minutes after setup on the MT7922. Over eight checks the station sent three packets with zero reported failures, both receive counters stopped and the last access point observation aged to 8.886 seconds. The installed service stopped with status 69. The Wi-Fi gateway remained unreachable after Xax exited, while Ethernet worked. Reconnecting the profile and cycling Wi-Fi found no networks. Manually reattaching the Wi-Fi driver restored reception. A similar failure on 161 involved an Xbox One controller. These observations establish a receive stall on the card. The trigger remains unknown.

After a later fallback from 36 to shared 149, an Xbox One and a Series X|S with a wired headset timed out 6 ms apart. Both receive paths again stopped for eight checks. The gateway was still unreachable several minutes after Xax exited. Reattaching only the MT7922 driver restored the saved profile and all eight Wi-Fi gateway checks passed. During the [early Xbox One departures](TEST.md#mt7922-xbox-one-reconnect-and-series-headset) the Series stayed connected on 40 and the station continued receiving on 149.

In a separate automatic reconnect, NetworkManager chose 6135 MHz. Xax released the controller AP and resumed on 5 GHz. The controller authenticated, then timed out eight times before stabilizing. The station and monitor continued receiving. A return to the same final channel can still involve an intervening band change.

With a one-time move to 5 GHz, the station tried to return to 6 GHz twice, each time about 316 seconds after connecting on 5 GHz. Each attempt interrupted Xbox traffic and the controller had to authenticate again. This led to the temporary access point restriction. A later receive stall occurred while the channel stayed fixed.

The MT7922 (`mt7921e`, PCI `14c3:0616`, Fedora kernel `7.3.8-300.fc45.x86_64`) accepted a 20 MHz Xbox AP alongside the 80 MHz Wi-Fi station on channel 44. Both controllers authenticated and delivered input, then timed out 7 ms apart. The monitor receive counter froze. The station still reported an association but its receive count stayed at 3,322 packets while its transmit count rose from 291 to 349. Gateway and HTTPS checks failed after Xax exited. Toggling Wi-Fi did not restore scanning. Reattaching the card to the stock driver restored reception.

Follow-up tests used the same 5 GHz access point via a temporary NetworkManager profile, with station power saving on and Ethernet available for recovery. HTTPS requests were bound to the Wi-Fi interface.

| Workload | Wi-Fi result | Controller result |
| --- | --- | --- |
| 190 seconds of sharing | All 66 small requests succeeded. A separate attempted download transferred zero bytes. Eight scans lasted about 13 seconds each. | The second pad needed a retry. During 14 seconds of stick movement, input averaged 93.2 and 93.1 Hz. Longest observed wake gaps were 153 and 149 ms. |
| Download with the desktop's Wi-Fi settings closed | A 128 KiB download succeeded before Xax started. A 6 MiB transfer capped at 512 KiB/s stalled during play. The station froze at 4,796 received packets and HTTPS still failed after Xax exited. | Both pads reached encrypted input, then both stopped responding. No scan event was reported during the failure. |

A later test used the installed service and one saved Xbox One controller. The card roamed to 5 GHz and delivered encrypted input. About 101 seconds after first input, the controller timed out. The station stopped receiving, the return to 6 GHz failed and an earlier version of the service paused NetworkManager on the disconnected card. Wi-Fi stayed down after stopping Xax and recovered after the card was reattached to its driver.

After the successful six-minute test, the installed service held channel 44 and disabled station power saving on the same card. About 91 seconds after first input, the controller timed out. Over eight checks the station sent five packets while both the station and monitor received zero. No roam was logged. Xax released the access point restriction, restored power saving and stopped without restarting. Reception remained frozen despite the station reporting a connection. Reattaching the card to its driver and activating the existing Wi-Fi profile restored reception on 6 GHz.

The [radio isolation test](TEST.md#isolate-a-shared-wi-fi-receive-stall) reproduced a failure without controllers, a monitor interface or a controller packet socket. On the same 5 GHz connection, the station alone received all 15 gateway replies over 140 seconds. After adding the closed Xbox AP, the first two probes succeeded. Three consecutive probes then failed. Both the main receive queue and a firmware event queue stopped advancing across the missed probes. The test stopped after 25 seconds of AP operation, before reaching either monitor phase.

During teardown the kernel reported `mt7921e: Message 00020002 (seq 10) timeout` and reloaded the firmware. Wi-Fi reconnected on 6 GHz without a manual driver reload. The timeout followed the missed replies. This run narrows the failure to a configuration with a concurrent AP but does not establish the original trigger or prove that every stall has the same cause.

A follow-up on channel 44 received all seven gateway replies in 60 seconds with the AP interface up and beaconing disabled. In that test, Xax recreated the interface for the conventional beacon. NetworkManager 1.58.1 accepted the request to leave it unmanaged, then started scanning on it and changed its address. Xax detected the change. NetworkManager crashed during teardown. Wi-Fi briefly reconnected on 6 GHz, lost the link and later recovered. The conventional phase completed only one probe and the experimental Xbox beacon never ran.

With the temporary interface reserved by udev, a software beacon test on channel 161 lost gateway replies around the first controller association. Xax never received the controller’s initial Hello. Five of ten gateway probes failed before shutdown. The original 6 GHz connection recovered. Disabling hardware beaconing alone did not protect the station.

If NetworkManager stops during cleanup, Xax still attempts to release the original supplicant restriction and restore power saving on the verified card. It skips the return roam in this case.

### Checking the link

Before sharing an MT7922, Xax checks whether the station is already stuck. If the associated access point was last seen at least eight seconds ago, it checks again after two seconds. It leaves the card alone if the entry remains stale, the peer is unchanged and the station sent at least three packets without any reception or change in beacon count.

The shared-mode guard samples receive counters once per second outside the input loop. It checks for a station with no new received packets or beacons. Xax stops sharing if any of these conditions holds.

- The station recorded at least three transmit failures in eight checks, even if the controller monitor still receives traffic.
- The controller monitor also stayed silent for eight checks, the station sent at least three packets and either its previously advancing beacon counter froze or its last connected controller timed out during the same gap.
- When the driver omits the beacon counter, Xax checks the [kernel’s cached observation time](https://codebrowser.dev/linux/linux/include/uapi/linux/nl80211.h.html#5341) for the associated access point on the same frequency. It first requires two fresh observations while the monitor is receiving. If both receivers then go silent for eight checks and the entry is at least eight seconds old, three transmissions or a controller timeout can confirm the freeze. Reading the cache does not trigger a scan.
- The monitor has never received a packet and the station transmitted at least three packets in each of two consecutive eight-check windows without receiving anything.

If the monitor previously received traffic, the guard remembers a controller timeout for up to 30 checks while both receive paths remain silent. Otherwise it remembers it for eight checks. This allows a delayed burst of outgoing traffic to confirm a stall without counting transmissions across a longer interval. New reception on either path clears the timeout evidence.

Xax warns when it lacks reception counters. One missing sample pauses the check and clears controller timeout evidence. Two consecutive missing samples, a change of access point, or a counter reset clear the window. Outgoing traffic alone cannot stop sharing. Shared mode leaves reconnection to the network manager. To deliberately reserve an idle card, select **Dedicated** in the tray or run `sudo xax wifi mode dedicated`.

If you stop Xax while both receivers remain frozen after a warning, Xax skips the return roam. Missing statistics and counter resets do not clear this precaution. It takes new reception or a changed station peer. On a confirmed stall, Xax also releases the controller interfaces and stops. The service reports the stall in `xax wifi status` and suppresses automatic restart. Check Wi-Fi before retrying with `sudo xax wifi on`. Use `sudo xax wifi off` to keep it disabled across reboots. Xax never resets the card. Stopping the Xbox session cannot guarantee that a stalled Wi-Fi driver will recover.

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
- **Session peaks** show the maximum time spent working in the input loop and, when Linux supplies timestamps, the maximum delay before Xax reads a monitor packet. These include setup and other players on the same radio. A large queue delay can explain long report gaps even when driver delay is small. The two peaks can come from different packets.
- **Wake gaps** show the median, 95th percentile and longest interval across the most recent 256 gaps between wake frames as seen at the packet socket. Large gaps can reflect missed frames or host scheduling. The measurements do not locate the cause.

If a controller drops out, detailed status keeps the previous rates under **Before loss**. In JSON, look for `recent_disconnects[].wifi_polling` in the device's wireless history or its offline entry. That sample ends at the last wake before the drop and excludes the wait for the disconnect timeout. A new connection starts with fresh counters. A session with less than a second of measurements has no sample.

The history also includes failed startup attempts. Compare `reconnects`, `associated_seconds` and the timestamps of new history entries at the start and end of a test to identify interruptions during play.

Compare one controller with two, then repeat with internet traffic in shared mode. A high polling rate alone cannot establish button-to-input latency.

### Intel `Unhandled alg` warnings

On the [Killer AX1650s](TEST.md#killer-ax1650s-shared-mode), the kernel logged `Unhandled alg: 0x3000707` and `Unhandled alg: 0x4000707` while both controllers delivered encrypted input. These warnings alone do not indicate a pairing failure. The card has no controller keys because Xax decrypts and verifies the frames in userspace. The [Intel driver](https://codebrowser.dev/linux/linux/drivers/net/wireless/intel/iwlwifi/mvm/rxmq.c.html#508) logs the warning before Xax receives the frame, so Xax cannot prevent it with a socket filter.

To check delivery, run `xax status 1 --port wifi:INTERFACE --watch` with your Wi-Fi interface and move a stick. Look for **encrypted** under **Link** and a rising **Last report** count. Repeat with slot 2 if needed. Idle controllers can show zero input. If reports stop during movement or **Reconnects** increases, check the [connection history](#check-polling-and-input-rates). For an installed service, compare it with `journalctl -b -u 'xax-wifi@*.service'`.

### Diagnose a receiver connection

Keep the receiver plugged in. Run `xax wifi diagnose --capture`, select the receiver and choose **1** if the controller is already saved or **2** to pair. The [guided tests](TEST.md#guided-wi-fi-diagnostics) cover Linux Wi-Fi on original, slim and integrated receivers. Use [a second card](TEST.md#wireless-capture) to observe an existing session, including direct USB.

In `xax wifi replay FILE --verbose`, find the association that failed. Look for Hello, initial metadata, identity verification, security Finished, key installation, encryption reply submission, protected metadata or protected gamepad capabilities, then input. Transfer events include byte counts. The JSONL steps `encryption` and `confirmed` retain their original names for compatibility. They mean **link key installed** and **encryption reply submitted**. Older session logs called the second step “enabled wireless encryption”. Delivery can still be unknown. Look for fresh protected data to establish that the controller switched.

An active status timeout occurs before authentication. A security message timeout counts bytes acknowledged by the controller protocol (GIP). The handshake can still progress. A protected metadata timeout means identification did not finish in time, even if polls continued. A protected capabilities timeout means Xax did not receive a valid Get Capabilities reply. The two-second Wi-Fi timeout means Xax accepted no new poll or fresh protected data during that interval. Repeated polls and rejected frames can still appear in the capture.

An **unmatched monitor copy** can explain that gap. Check the TX result, extra byte count, whether those bytes were all zero and whether the original radiotap layout was accepted. For instance, a 28-byte encryption reply may appear as 32 bytes in a local TX report. This is consistent with [mt76 USB transfer padding](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76x02_usb_core.c.html#46). A matched slim receiver failure with this padding appears as `padded_failure` in `protected_setup`. Check `encryption_reply` for the actual retry. Padded positive reports remain unmatched on all receivers and cannot cancel a retry. The exact bytes sent over the air and the controller’s response require separate evidence.

- Zero accepted polls with no fresh protected data means Xax saw no receive window in which to send the queued commands.
- An Identify submission with no reply means Xax handed the command to the driver. Check the capture for retries and compare with an independent observer if necessary.
- Authenticated frames passed CCMP verification. Fresh frames also passed the link and replay checks. Invalid protected frames and unexpected clear data have separate counters.
- For each association, the report samples the first four authenticated frames and the first four rejected during CCMP validation. Match them to the capture by time, Wi-Fi sequence number, traffic ID and retry flag. Check the protected body length and signal. A rejection identifies the failed check, such as an incomplete header, unexpected key control bits, a zero packet number or a verification failure. Verification failure alone cannot identify the underlying cause. No CCMP packet numbers, keys, tags or payloads are saved.

The counters start with the first submitted encryption reply for each association and stop at setup completion, disconnection or trial exit. The summary shows elapsed times from that submission. Driver reports can arrive after encrypted input starts. Xax lists the first unmatched encryption copy separately, even if it arrived after the setup counters stopped. Its timestamp measures when Xax saw the copy. It cannot establish when the frame went over the air. The trace separates replies to repeated controller requests from the host’s single retry after a negative ACK. It records the first poll, repeated poll, invalid protected frame, unexpected clear data, authenticated frame and fresh data when present. With no fresh protected response, the encryption check is inconclusive even if the driver reported an ACK.

Match the first 32 protected command attempts per association to the accompanying capture using the report-relative timestamps and Wi-Fi sequence numbers. A rejected write can reuse the same sequence on a later poll. For extended gamepads, look for `get_capabilities`, `capabilities_ack` when requested and `start`. For other gamepads, look for Pause, Identify, its retry and metadata ACKs. Compare the channel and protected TX reports. Monitor rejections and socket drops cover the entire trial. The AP and monitor counters show the change in Linux packet, error and drop counts during the trial. A missing counter means it was unavailable or reset. Missing frames alone cannot identify a failed transmission or prove a driver defect.

To reproduce the reported slim adapter failure on channel 1, run `xax wifi diagnose --port 1-2 --channel 1 --capture` using the actual USB port from `xax probe`. This starts on the requested channel if the receiver and Linux allow it. An unavailable channel stops the active test. Captured receiver tests prefer channels 1 and 36 and include a second permitted band after either a pass or a setup failure. The guide offers a [second radio](TEST.md#wireless-capture) for a simultaneous view. If one is unavailable, type `y` to continue with local evidence. For a working Direct USB comparison, use only a session already running with your own firmware. Skip this step if you do not have it. Use `xax wifi replay WIFI_REPORT --compare USB_REPORT` with the two JSONL files. Record the actual channel in each run. A successful USB test on 5 GHz alone cannot isolate a failure on 2.4 GHz.

The `delivery` records use microseconds relative to the report start. Signed offsets show when the local and independent radios saw a candidate header relative to submission or validation. Look for a local TX indication without an independent copy, protected replies present only on the independent radio, or polling that stops on both. Check the stated coverage, drops, capture limits and channel before interpreting silence. A timely ACK has no sequence number to link it conclusively to a command. Local TX indications and independent observations leave the normal driver’s delivery decisions unchanged. A zero packet number followed by fresh encrypted input indicates recovery. Compare `host` events and power changes with the failing trial and distinguish earlier probe counters from events during setup.

### Measure host timing on other Wi-Fi cards

For a generic card with a saved controller, leave the service off and start a foreground session with timing enabled. The MT7922 and Xbox adapters ignore this setting.

```sh
sudo env XAX_WIFI_TIMING=1 ./target/release/xax wifi run INTERFACE --share --saved
```

Move a stick and try rumble, then stop with Ctrl-C. Xax prints socket packet and drop counts, the median, 95th and 99th percentiles and the maximum of up to 1,024 recent samples per measurement. It keeps no packet contents in the timing history.

- **Monitor timestamp to read** includes kernel delivery and host scheduling. Missing or future receive timestamps produce no sample.
- **Monitor read to first submission** measures the first successful send while handling each packet. Commands and empty replies have separate setup and play measurements. AP replies and monitor pairing retries also have their own measurements. Failed attempts have separate timings. Counts distinguish accepted, rejected and unconfirmed sends.
- **Management submission to nl80211 status** measures when Xax processes matching pairing and encryption reports. Acknowledgments and negative reports have separate totals and timings. The summary also counts submissions without a matching status, including those still pending at shutdown or evicted from the 32-entry tracking queue. Missing feedback leaves delivery unknown.
- **Receive diagnostics** count complete monitor reads and classify rejected frames by the first failed check. Examples include bad FCS, missing padding, an unexpected channel, duplicate polls, missing keys and invalid protected data. Truncated reads, socket drops, malformed nl80211 messages, feedback read errors and unmatched reports are counted separately. These counts never trigger retries. A complete read can also be a management frame or a transmit report, so subtracting the rejection total does not give the number of input reports.

Packet and drop counts cover the filtered monitor socket. They cannot detect frames discarded by the firmware. Host submission and status times do not establish when the frame went on air. The [optional USB comparisons](TEST.md#optional-usb-comparisons) let a second radio observe management and QoS traffic. Timing is off by default.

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
