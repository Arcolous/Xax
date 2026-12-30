# Xbox receiver wake firmware

The installed driver embeds the [receiver image](mt76x2/) and listens throughout suspend. Use [TEST.md](../../TEST.md#sleep-and-wake) for normal wake and reconnect checks. The experiments below isolate radio handoff, RAM execution and USB signaling. Run them from the repository root as a regular user. The [test harness](../../tests/wake-listener.sh) uses sudo for hardware access.

## NDS32 cross-build

The host driver runs in Rust. The receiver runs freestanding C with assembly startup and register access. The [receive](../../tests/wake-rx.c) and [USB](../../tests/wake-usb.c) simulations compile the same C sources against simulated registers.

```sh
bash tests/wake-listener.sh --check
```

The host checks need cached Cargo dependencies, Python 3 and a C compiler. For the RAM tests, put the [kernel.org cross-toolchain](https://www.kernel.org/pub/tools/crosstool/) (`nds32le-linux` GCC 12.2.0 and binutils) on `PATH` or set `CROSS_COMPILE` to the full prefix ending in `nds32le-linux-`.

```sh
bash firmware/wake/build.sh
bash tests/wake-listener.sh --ram-check
```

The build checks the ELF target, entry point, memory limits, unresolved symbols and relocations. Output goes to `target/wake/nds32/`. The second command also checks the host self-test, simulates upload and compares the linked receive image with the bundled files. Both checks are offline and leave USB alone.

Both models use the same linked instructions. The slim loader transfers the first 64 bytes (the reset vectors) last. On the MT7612 revision Xax skips the ROM patch semaphore, matching the [Linux loader](https://codebrowser.dev/linux/linux/drivers/net/wireless/mediatek/mt76/mt76x2/usb_mcu.c.html#59). The offline tests check per-model USB descriptors, transfer order and the return path. They cannot establish that a physical adapter wakes the host.

To regenerate the embedded image after a reviewed source change, run `bash firmware/wake/build.sh --rx` with the same toolchain. The two files to review and copy from `target/wake/nds32/rx/` to `firmware/wake/mt76x2/` are `ram.text` and `ram.constants`. Rerun `bash tests/wake-listener.sh --ram-check` to verify the copy. Normal builds use the embedded files directly.

## Radio handoff

**These experiments interrupt the receiver service. Keep the adapter within reach. A stalled adapter may continue transmitting until unplugged.** Start with a [supported original or slim adapter](../../WIFI.md#wireless-wake) online under `mt76x2u`. Record `PORT` and the last working `CHANNEL` from `xax status`. Turn off all controllers and close pairing.

Choose one mode per run. The harness pauses that receiver’s service, starts a Linux AP with pairing closed, verifies the beacon in hardware and detaches the selected USB interface.

```sh
bash tests/wake-listener.sh --handoff PORT CHANNEL
```

| Mode | What the test checks | How to finish |
| --- | --- | --- |
| `--handoff` | The beacon, clock and transmit counter remain active for 350 ms after detachment. The test then requests radio shutdown. | Unplug at the prompt and reconnect. |
| `--handoff-reset` | Once transmit and receive are idle, one vendor reset clears the firmware ready flag. A flag that stays set is inconclusive. | Unplug at the prompt and reconnect. |
| `--handoff-rebind` | Linux recreates the wireless interface on the same USB device after reset. | Leave it plugged in. Turn on one saved controller after service restart and move a stick. Require encrypted input. |

These modes upload no firmware. **Unplug for five seconds and reconnect if prompted, if detachment stalls for five seconds or if Linux takes more than ten seconds to reclaim the adapter.**

## Radio handoff to RAM

Run the [cross-build checks](#nds32-cross-build) first. Use the same [connected receiver setup](#radio-handoff) and replace `--handoff` with one of the following modes. The test program runs from volatile memory. It verifies the idle MAC, closed beacon and clocks before enabling any receive operation.

| Mode | Expected result |
| --- | --- |
| `--handoff-ram` | Two tagged replies and a radio clock advancing with the USB frame counter. The radio stays idle. Unplug at the prompt. |
| `--handoff-return` | The RAM program serves the cached USB descriptors through reset and returns to the stock loader. Keep the adapter connected and check encrypted input after restart. |
| `--handoff-rx` | At the listening prompt, turn on one saved controller without pressing sync. Expect a matching association request within 15 seconds. The host and port stay awake. Unplug at the prompt. |

The receive image gets the closed beacon and up to 16 saved addresses, without pairing keys. A timeout, communication error or missing stop confirmation fails the receive test. Check aggregate frame counts, CRC and PHY errors, duplicates and overflows. Frame categories overlap and saturate at 255.

**Unplug for five seconds and reconnect if prompted, after a five-second stall before listening, after 20 seconds of listening without a result or after ten seconds waiting for driver reclaim.** Check `xax status` after the service restarts.

## Original adapter RAM test

**Start unplugged for these two modes only.** They require the cross-toolchain and an original `045e:02e6` with ASIC revision `76320044`. Record the port with `xax probe`, switch off controllers and unplug the adapter. The harness suppresses automatic startup for the selected port and temporarily removes the unused `mt76x2u` module. It stops if another device uses that driver.

Run one command per trial. Connect the same adapter to the same port only when prompted. The PC stays awake and the radio stays in reset. Do not install these test images as system firmware.

```sh
bash tests/wake-listener.sh --ram-test PORT
bash tests/wake-listener.sh --usb-test PORT
```

- `--ram-test` checks cold boot, the listener self-test, two distinct USB status replies and an advancing frame counter. A blinking light alone cannot establish a pass.
- `--usb-test` temporarily enables port autosuspend. Leave the button released for the first host-initiated resume. Expect zero pulses. During the second suspend, press and release the dongle button once at the prompt. A synthetic request must cause one pulse and Linux must report the port active before another USB request. This verifies port wake in isolation.

Unplug at the prompt and wait for normal driver loading to be restored before reconnecting, including after a failure.

## USB port wake from a saved controller

**Experimental.** Radio current during USB suspend has not been measured and may exceed the [USB suspend budget](https://compliance.usb.org/index.asp?UpdateFile=Electrical). A stalled receiver can keep beaconing until unplugged.

Use the [connected RAM test setup](#radio-handoff-to-ram) with the service online, all controllers off and pairing closed. The PC stays awake.

```sh
bash tests/wake-listener.sh --handoff-wake PORT CHANNEL
```

The test checks the same closed beacon and clocks before temporarily allowing autosuspend on this dongle. It leaves the autosuspend delay, system wake policy, hubs and computer Wi-Fi alone. Only USB suspend starts the radio. **At “USB suspended” turn on one saved controller normally.** It will flash without connecting. The receiver listens for up to 15 seconds. It must stop the MAC and receive queue on a match before issuing one pulse. Linux must report the port active before the test sends any more USB requests. A host timeout cannot count as a wake.

Leave the controller on. The test checks that Linux reclaimed the same adapter and that encrypted input returned after the service restarted. **Unplug for five seconds and reconnect if prompted, if detachment stalls for five seconds before the USB wait, if listening exceeds 20 seconds or if driver reclaim takes over ten seconds.** The PC stays awake throughout.

## One system sleep cycle

**Experimental.** Save your work and keep a normal PC wake control available. Sleep interrupts networking. Use the same starting conditions and cross-compiler as the [port wake test](#usb-port-wake-from-a-saved-controller). The installed `xax-sleep.service` must participate in the system sleep transaction.

```sh
bash tests/wake-listener.sh --handoff-sleep PORT CHANNEL
```

At the prompt, suspend the PC within 60 seconds. The script never requests system sleep. The receiver waits silently for Linux to authorize and suspend USB. Once the PC is fully asleep, turn on one saved controller immediately. If the PC stays asleep for 15 seconds, wake it normally. Leave the controller on, unlock and move a stick.

The test temporarily enables only the selected receiver’s USB wake setting, then restores it on return. It checks for one completed system suspend, a saved association, a single wake pulse, Linux’s post-suspend status check, the original USB device and encrypted input. Record whether you needed another wake control. A pulse alone cannot identify what woke the PC. Unplug the receiver for five seconds and reconnect if prompted or if driver reclaim stalls for ten seconds.
