<h1 align="center">
  <img src="assets/xax.svg" alt="Xax" width="312">
</h1>

`Xax` is a Linux userspace driver for Xbox Wireless Controllers and compatible accessories. By default, the original and slim Xbox Wireless Adapters use your distribution’s MediaTek `mt76x2u` firmware. You can also connect controllers through a compatible Wi-Fi card (experimental).

## Features

See [hardware compatibility](#hardware-compatibility) for features and test coverage by device.

- **Input and feedback** — Controller buttons, sticks, triggers and rumble, plus input from compatible accessories and force feedback on supported wheels.
- **LEDs** — Adapter pairing and connection lights, controller startup indicators and adjustable lighting on compatible flight sticks.
- **Battery** — Four estimated charge levels and charging status on devices that report them.
- **[Desktop tray](#desktop-tray)** — Pair and rename controllers, check batteries, test rumble, mute headsets and run diagnostics.
- **[Desktop audio](#desktop-audio)** — Microphone capture, playback and mixer controls for compatible headsets through PipeWire.
- **Power management** — Xax inhibits automatic sleep during controller use. Paired controllers can wake the PC from suspend on supported [Xbox adapters](WIFI.md#wireless-wake).
- **Share button** — Use the physical Share button on supported controllers.
- **Computer Wi-Fi (experimental)** — [Use a compatible Wi-Fi card](WIFI.md#wi-fi-card-compatibility) for controllers. This is off by default. An Xbox adapter takes priority when plugged in.

## Install

For a first install or a switch from direct USB, unplug the Xbox dongle, run `./install.sh` here and reconnect it when installation finishes. A cold replug clears a previous direct USB image and applies the desktop rules from the first USB event. Subsequent stock-driver updates can run with the dongle plugged in.

To install the [latest stable release](https://github.com/Arcolous/Xax/releases/latest), open a terminal and run these commands as your regular user.

On Steam Deck, follow the [SteamOS setup](#steamos-setup) below.

```sh
git clone -b stable https://github.com/Arcolous/Xax.git &&
cd Xax &&
./install.sh
```

On **Fedora** and **Ubuntu**, it installs missing packages automatically, including the PipeWire tools for headset audio. On other distributions except SteamOS, install the [system dependencies](#manual-dependency-installation) before running `./install.sh`.

You don't need to install Rust separately. Outside SteamOS, the installer uses your existing Rust and Cargo if they meet the minimum in `Cargo.toml`. If either is missing or too old, it uses Rustup to obtain the required version. If Rustup is also missing, the installer downloads it with `curl` and caches it under `${XDG_CACHE_HOME:-$HOME/.cache}/xax/rust` for future builds.

### Update

Stop any foreground `xax run` and open a terminal in the Xax directory. If you previously cloned `master` or checked out a release tag, run `git fetch origin && git switch stable` once.

To update to the latest stable release, run

```sh
git pull && ./install.sh
```

### SteamOS setup

Steam Deck support is experimental. You’ll need an internet connection for installation.

1. Switch to **Desktop Mode** and open Konsole.
2. If you haven’t set a password for `sudo`, run `passwd`.
3. Run the first command block under [Install](#install) as your regular user.
4. Connect the Xbox Wireless Adapter through a USB-C adapter or dock. Press the adapter’s pairing button, then hold the controller’s pairing button until the light stays on.
5. Return to Gaming Mode and check **Settings → Controller**.

To check the adapter in Konsole, run `/var/lib/xax/xax probe`. Use `/var/lib/xax/xax` in place of `xax` throughout this guide.

Xax should survive normal SteamOS updates. If you installed an earlier version, run `./install.sh` once from the latest source before your next SteamOS update.

## Hardware compatibility

The original Xbox Wireless Adapter and original Xbox One Wireless Controller have been tested together on Linux. The tables separate the features Xax implements from the tests behind them.

- **Hardware** — Tested with the physical device, including on earlier Xax versions.
- **Simulated** — Tests imitate the device in software.
- **Capture** — Tests use [recorded Windows traffic](TEST.md#windows-capture-tests).
- **Shared** — Tests cover the device type. Compatibility with a specific model is still unknown.

Devices without a **Hardware** result still need physical testing. See [hardware results](WIFI.md#hardware-results) and [how to test your setup](TEST.md#hardware-test-specification).

### Wireless adapters

| Adapter | Xax support | Test coverage |
| --- | --- | --- |
| Original Xbox Wireless Adapter (`045e:02e6`) | Pairing, multiple controllers, indicator light and PC wake | **Hardware** — two controllers, re-pairing, button, light and wake from suspend |
| Xbox Wireless Adapter v2 (slim, model 1790, `045e:02fe`) | Pairing, multiple controllers, indicator light and PC wake | **Simulated + capture** — USB transfers and recorded controller traffic |
| Integrated Xbox Wireless receivers (`045e:02f9`, `045e:091e`) | Experimental Linux driver binding. Pair with `xax pair`. No PC wake. | **Simulated** — USB layout, chip revision and driver binding for both models |

### Controllers and gamepads

| Controller | Xax support | Test coverage |
| --- | --- | --- |
| Original Xbox One (`045e:02d1`) | Gamepad input, rumble and battery status | **Hardware** — two controllers with independent input, rumble and battery reporting |
| Revised Xbox One (model 1697) | Uses standard gamepad support | **Shared** — gamepad input |
| Xbox One S (model 1708, `045e:02ea`) | Standard gamepad input | **Simulated + capture** — buttons, sticks, triggers and recorded connection data |
| Xbox Elite Series 1 (`045e:02e3`) | Gamepad input and [independent paddles](#elite-paddles) | **Simulated** — encrypted input, paddles, Guide, battery, startup light, rumble commands and reconnects |
| Xbox Elite Series 2 (`045e:0b00`) | Gamepad input, [independent paddles and profile slots](#elite-paddles) | **Simulated + capture** — input, paddles, profile changes and recorded connection data |
| Xbox Wireless Controller for Series X\|S (`045e:0b12`) | Gamepad input and Share button | **Hardware** — encrypted input on firmware 5.9.2709.0 with the original adapter. **Simulated** — Share on 5.13 and 5.23 |
| Xbox Adaptive Controller (`045e:0b0a`) | Recognized as a gamepad | **Shared** — adaptive controls remain unverified |
| Third-party Xbox Wireless gamepads | Depends on the controls the device reports | **Shared** — standard gamepad input |

#### Elite paddles

Xax reports P1–P4 as Linux `BTN_GRIPR`, `BTN_GRIPR2`, `BTN_GRIPL` and `BTN_GRIPL2`, respectively. Applications need to recognize these buttons to bind them. Xax does not edit saved profiles.

**Original Elite** — Unmap the paddles in the active controller profile to bind them independently. When the controller reports different mapped and raw button states, Xax releases all four independent buttons and keeps the mapped input. This model does not report a profile slot.

**Elite Series 2** — Select the default profile (all three profile lights off) to bind P1–P4 independently. The active slot appears as `ABS_PROFILE` (0–3). Selecting a custom slot (1–3) releases the independent buttons and leaves the controller's saved mappings in effect.

### Accessories

| Accessory | Xax support | Test coverage |
| --- | --- | --- |
| Xbox One Chatpad | Keyboard input with user approval | **Simulated** — key presses, approval and revocation |
| Xbox One Chat Headset | Mono audio and volume reporting | **Simulated** — audio setup and volume reports |
| Xbox Controller Headset (`045e:02f6`, 3.5 mm jack) | 48 kHz stereo playback, 24 kHz microphone and mixer controls | **Hardware** — hot-plug, stereo playback, desktop detection and mixer changes on Series X\|S. Microphone samples verified in simulation. |
| Xbox One Stereo Headset Adapter with a headset | [Headset audio](#desktop-audio) and mixer controls | **Shared** — playback, microphone and mixer tests |
| Racing wheel and pedals | Steering, pedals, connection state, [angle adjustment and force feedback](#battery-and-accessory-controls) on compatible wheels | **Shared** — wheel input, configuration and force feedback tests |
| Flight stick | Stick, throttle, buttons and [LED controls](#battery-and-accessory-controls) | **Shared** — axis and button tests |
| Arcade stick | Stick, buttons and advertised button information | **Shared** — axis, button and descriptor tests |
| Navigation controller | D-pad and buttons | **Shared** — navigation input tests |

### Manual dependency installation

Run the commands for your distribution from the Xax directory. `--skip-deps` skips only system package installation.

**Fedora**

```sh
sudo dnf install gcc glibc-devel pkgconf-pkg-config openssl-devel ca-certificates \
    mt7xxx-firmware pipewire-utils libnotify polkit util-linux-core systemd systemd-udev
command -v curl >/dev/null || sudo dnf install curl
./install.sh --skip-deps
```

**Ubuntu**

On Ubuntu 26.04 and later, install `linux-firmware-mediatek`. On earlier releases the receiver files are part of `linux-firmware`.

```sh
sudo apt update
sudo apt install build-essential pkg-config libssl-dev ca-certificates curl \
    pipewire-bin libnotify-bin pkexec util-linux systemd udev
./install.sh --skip-deps
```

On other distributions, install a C toolchain, `pkg-config`, OpenSSL development headers, CA certificates, `curl`, `flock`, systemd (including `libsystemd.so.0`) and udev. Headset audio requires `pw-cli` with `--monitor` and PipeWire’s `libpipewire-module-pipe-tunnel`. Install `notify-send` with `--action` support for desktop approvals and [`pkexec`](https://polkit.pages.freedesktop.org/polkit/pkexec.1.html) for tray Wi-Fi settings. Then run `./install.sh`.

### Choose a radio

| Goal | Command |
| --- | --- |
| Use the receiver’s own radio | `./install.sh` |
| Disable native wake for this install | `./install.sh --no-native-wake` |
| Show Wi-Fi options and the current setting | `xax wifi` |
| Use your Wi-Fi card when no dongle is connected | `sudo xax wifi on` |
| Choose a specific card if several are available | `sudo xax wifi on INTERFACE` |
| Check the saved mode and service state | `xax wifi mode` and `xax wifi status` |
| Use the card with or without a Wi-Fi connection (default) | `sudo xax wifi mode shared` |
| Reserve a disconnected card | `sudo xax wifi mode dedicated` |
| Stop and disable the computer-card service | `sudo xax wifi off` |
| Keep a card with its own profile selected for a foreground session | `sudo xax wifi run INTERFACE --wifi-only` |
| Use direct USB for one explicitly selected receiver model | `./install.sh --usb-firmware /path/to/02e6.bin` |

The [optional Wi-Fi service](WIFI.md#dongle-priority) is off by default. Run `sudo xax wifi on` to enable it across reboots. [First pairing without a dongle](TEST.md#fresh-pairing-without-a-dongle) is experimental, even on cards that reconnect saved controllers reliably. With no receiver attached, `xax probe`, `xax status` and controller commands automatically use the enabled card. Plugging in an Xbox receiver gives it priority.

**Shared** is the default when using a computer card. Xax [prefers 5 GHz](WIFI.md#internet-on-the-same-radio) on the same network and can fall back to 2.4 GHz. When Wi-Fi is disconnected, Xax [runs independently](WIFI.md#shared-mode-without-a-connection). With Ethernet carrying the default route, Xax can [pause scans and automatic connections](WIFI.md#background-scans-during-play) on the disconnected card during play. Compatible radios can keep active controllers on their own channel while Wi-Fi connects on another. Scans and channel changes can still interrupt input. Xax keeps the Linux gamepad open for up to 60 seconds while a controller reconnects.

At startup with saved controllers, automatic sharing on compatible cards [looks for the least congested separate 5 GHz Xbox channel](WIFI.md#separate-channel-selection-at-startup) outside the host Wi-Fi block. Xax can start one passive scan before setup. If Wi-Fi is already scanning, Xax waits for results and retries the request once if needed. It falls back to the shared channel if it cannot find or use a suitable alternative. During play, [passive optimization](WIFI.md#passive-optimization-in-shared-mode) learns from controller traffic without requesting network scans. If recent measurements favor sharing again, Xax waits until every controller disconnects or all controllers and headsets have been idle for 60 seconds. Reconnecting can still take several seconds. During pairing, setup and play, Xax can [defer periodic scans and shorten network list refreshes](WIFI.md#background-scans-during-play) while keeping weak-signal scans available. On 6 GHz, Xax needs a temporary move to 5 GHz and holds that access point during play. Sharing can temporarily disable Wi-Fi power saving, increasing battery use. Xax leaves saved network profiles unchanged. It can [remember active and idle reply timings](WIFI.md#automatic-timing-recovery) for each card and controller.

**Sharing can interrupt Wi-Fi, even after Xax exits.** If Xax detects a [receive stall](WIFI.md#checking-the-link), it stops and leaves recovery to the network manager.

**Dedicated** waits for an idle card. Xax [scans Xbox channels](WIFI.md#automatic-channel-scanning) for pairing and reconnects. After repeated link problems, [automatic optimization](WIFI.md#automatic-channel-optimization) can try another channel once the last player disconnects. Xax pauses NetworkManager’s network scans and automatic connections when NetworkManager and `nmcli` both support it (1.58 or later). Use another interface for internet access.

Replace `INTERFACE` with your Wi-Fi card’s name. Stop the service before starting a manual session on that card. Manual commands default to sharing. Use `--dedicated` to select an idle card, or `--channel N` to lock it to one channel. For manual sessions, add `--port wifi:INTERFACE` to controller commands.


### Pairing and service management

For computer Wi-Fi, check that `xax wifi status` shows `shared` or `dedicated`. When a single Xax profile has saved devices, the service reuses it. Pairing, unpairing and preference changes also apply when that receiver returns. Without a previous profile, Xax uses the card’s own identity.

For USB, plug in the adapter. Xax starts a service for each supported adapter and stops it when you unplug it. Use `xax probe` to check the bound driver and any radio block. Leave the dongle’s station disconnected and down. With NetworkManager, Xax’s udev rule marks the Xbox adapter unmanaged. If you changed drivers, unplug and reinsert the dongle to start from a cold radio.

1. Run `xax pair` or press the adapter’s pairing button. The original dongle blinks while the 60-second pairing window is open. Use `xax status --watch` on any model.
2. Turn on the controller and hold its pairing button until the Xbox light flashes rapidly. Check for an [approval request](#uncertified-devices) if the device has an unfamiliar issuer. Repeat both steps for each new controller.
3. To reconnect a paired controller, press the Xbox button.

**For computer Wi-Fi, start with `xax pair --wait` and the pad off.** Power it on normally, then hold sync until the light flashes rapidly. You can press sync whether or not Xax prints `Prepared a directed reply`. Leave the command running and follow the latest instruction in the terminal or tray.

- **Controller address learned** or **Restart the same controller** means turn it off and back on immediately, then hold sync until the light flashes rapidly.
- **Hold sync again on the same controller** means leave it on, or turn it on if needed, then hold sync until the light flashes rapidly. Finish before the countdown ends.

See [pairing on a Wi-Fi card](WIFI.md#pair-and-check-input).

Use `xax pair --wait` to keep the command open until the controller connects. It prints the device name and slot once setup is complete. Gamepads that complete the [encrypted capabilities exchange](WIFI.md#diagnose-a-receiver-connection) can connect while the sticks are still. Other gamepads finish setup with their first valid main input report. The command exits with an error if pairing times out, fails or is cancelled. Only one command can wait per adapter. A second waiter replaces the first.

Plain `xax pair` returns immediately. Use `xax status --watch` to follow pairing started from the command line or the adapter button. The window closes when a device responds. Verification can take up to another 60 seconds. If the controller is saved but the wireless link drops during encryption setup, leave it on. Xax keeps waiting for that controller to reconnect within the original verification period.

To stop early, run `xax pair --stop`. This closes the pairing window and cancels any unfinished invitation. Already paired devices stay paired. With multiple adapters, use the same port for both commands, for example `xax pair --stop --port 1-3`.

Run `xax paired` to see saved devices and their current slots. Use `xax power-off 2` to turn off the gamepad in slot 2 while keeping it paired. To disconnect and forget it, run `xax unpair 2`. Slots 1–16 select the device connected at the time the command runs. Slots can change after reconnecting.

For an offline or pending device, or to target a specific controller regardless of slot changes, run `xax unpair DEVICE_ID` with the 12-digit hexadecimal ID from the first column.

When you unpair a connected wireless gamepad, Xax asks only that gamepad to turn off. If its Xbox light stays on or keeps flashing, hold the Xbox button until the light goes out. To pair again, run `xax pair --wait`, turn the controller back on and hold its pairing button until the light flashes rapidly.

With multiple adapters, append `--port PORT` to these commands, for example `xax pair --port 1-3`. Find the port with `xax probe`. On SteamOS, use `/var/lib/xax/xax` in place of `xax`.

| Task | Command |
| --- | --- |
| Show the installed CLI version and Git revision when available | `xax --version` |
| Check receiver ports, drivers and wireless interfaces | `xax probe` |
| List connected devices, event numbers, batteries and accessory control IDs | `xax status` |
| List saved names, device IDs and current slots | `xax paired` |
| Show naming commands and an example | `xax rename --help` |
| List active services | `systemctl list-units 'xax@*.service' 'xax-wifi@*.service'` |
| Follow the driver log | `journalctl -b -f -u 'xax@*.service' -u 'xax-wifi@*.service'` |
| Reinstall from the current checkout | `./install.sh --reinstall` |
| Remove Xax | `./uninstall.sh` |


### Desktop tray

The Xax icon starts at desktop login. Its badge counts connected controllers. Choose **Hide tray icon** to hide it across logins and run `xax tray show` to restore it.

- Select a controller to identify it, test rumble or turn it off. **Details** shows signal strength, channel and live input and wake rates when available. With more than four connected devices on one adapter, open **Connected devices** first.
- Open **Paired devices** under the relevant adapter to manage saved devices even when they’re off. Offline names include the last four digits of the device ID. **Unpair…** asks for confirmation.
- Choose **Rename…** on a connected or saved device to enter a nickname. Xax uses Zenity or KDialog when available and otherwise opens a terminal. **Clear nickname** restores the model name. The tray updates immediately and the Linux input name changes on reconnect.
- For a headset attached to a controller, open **Headset** to mute the microphone or speakers. Standalone headsets have their own menu. Xax silences each checked stream using the headset’s reported mute state. Some models only support the physical controls.
- **Wi-Fi** controls the computer card and sharing mode. **Diagnostics** works with both USB receivers and Wi-Fi cards. It shows Xax and driver versions, opens **Live status…** in a terminal and offers [guided tests or a read-only report](#diagnose-a-wi-fi-card-or-xbox-receiver).

### Uncertified devices

If the tray shows **Review pairing**, approve only a device you trust and started pairing yourself. You can also use the desktop notification or the one-time `xax approve` or `xax deny` command shown by `xax status`.

**Review Chatpad** requests separate permission to type and send keyboard shortcuts. Denying it leaves the controller usable. To change your choice on a user-approved device, open **Chatpad → Allow keyboard input**. In a read-only session the choice lasts only for that connection.

### Live device status

Run `xax status` as your regular user. It reads the running driver's state without claiming the USB adapter. Each adapter shows its USB port or `wifi:INTERFACE`, active transport (`wifi` or `direct_usb` in JSON), pairing countdown, connected count and wireless slots. Devices still authenticating appear separately from the connected count. Accessories appear under their parent device. Each controller and accessory shows its own vendor and product ID (`VID:PID`) beside its name when available.

| Command | Output |
| --- | --- |
| `xax status 2` | Device details, wireless history and USB diagnostics for slot 2 on each adapter. |
| `xax status --port 1-3 2` | Slot 2 on USB port `1-3` only. |
| `xax status --watch` | Refresh about once a second until Ctrl-C, including adapter changes. |
| `xax status --json` | One JSON object with an `adapters` array. |
| `xax status --watch --json` | One complete JSON object per line for scripts. |

Use `xax --version` to check the installed CLI and `xax status SLOT` to check the running driver. When the versions differ, `xax status` shows both. JSON includes `driver_version` when available and sets `version_mismatch` on a known difference. Xax compares Git revisions only when both builds include one.

When the automatic Wi-Fi service is waiting, `xax wifi status` and the tray show why. Use `xax status --port wifi:INTERFACE --json` to inspect that card even while an Xbox receiver is in use. A waiting card reports `online: false` with `wifi_service.state`. A failed start also includes `reason` and `retry`.

Slots (1–16) and control IDs can change on reconnect. A slot filter limits the device list while `connected` counts all ready devices on the adapter. Battery percentages are estimates. Audio status shows which desktop streams are available while the wireless headset stream is running. Both directions show as inactive during an idle pause.

A gamepad shows `Starting` (`starting` in JSON) while Xax waits for confirmation that it is active. After Xax verifies encrypted metadata or capabilities, a fresh encrypted full-power status or a valid main report completes setup. Both legacy one-byte status and extended status with optional event records are accepted. Main and overflow input must each fit one unfragmented 64-byte GIP message, including its header. A connected controller can show zero reports until you use a control. Xax retries an unanswered START up to three times at 500 ms intervals. After about two seconds without a response, Xax disconnects that gamepad and records the reason in `xax status SLOT`.

Each connection starts with fresh signal and input readings. Unavailable values appear as `null` in JSON.

- **Hz wake** measures the controller’s polling and data frames during use. **Hz input** measures input reports delivered to Linux, which can slow down when controls are at rest. Check PC wake support separately with `xax probe`.
- **Last input** (`last_activity_seconds_ago`) counts seconds since the controller last registered activity. Held buttons and stick or trigger movement above the idle thresholds count. Resting reports and radio traffic leave the timer alone.
- **Report gap** measures time between successful primary input reports. A controller that sends fewer reports at rest can show long gaps while idle.
- **Wrong size** (`wireless.input_size_mismatch`) counts rejected primary gamepad reports with an unexpected length. It shows the most recent received and advertised sizes in bytes, even if no input has been delivered yet.
- **Audio** shows how many 8 ms periods Xax submitted to the Linux Wi-Fi driver, how many carried rumble and how many Xax dropped. Detailed status separates replacements by newer traffic, expired periods, full queues and frame size limits. In `xax status --json`, see `wireless.dropped_audio_periods` and `wireless.audio_delivery`. These counters cannot confirm that the controller played a period. See [stereo playback on the MT7922](WIFI.md#stereo-on-the-mt7922) for a measured limitation on shared Wi-Fi.
- **Driver delay** (`wireless.driver_delay`) measures the time from the USB reader or wireless socket returning a packet to Xax delivering the primary report to Linux. It includes time waiting in Xax’s queue. The median (p50), 95th percentile (p95) and maximum cover the last 256 reports per controller, or all reports so far if fewer. The display and JSON use microseconds. Wireless travel time and game rendering are outside this measurement.
- **Session peaks** (`input_timing`) appear in detailed Linux Wi-Fi status. `max_queue_us` measures the longest interval from a monitor packet’s kernel timestamp to the read, when available. `max_work_us` measures the longest input loop iteration excluding the socket wait. Both values cover the whole radio session and use microseconds.
- **Profile** (`profile`) shows the most recent valid Elite Series 2 slot. Zero means Default and 1–3 are custom profiles. The original Elite does not report a slot.
- **Paddle input** (`capabilities.paddle_input`) appears on Elite Series 2 firmware that sends separate paddle reports. The enable request can be `pending`, `acknowledged` or `unconfirmed`. Only `observed` means Xax received a valid paddle report.
- **Signal** (`signal_dbm`) shows the strongest receive chain from the last valid radio sample for this device. Values closer to zero indicate a stronger signal. This is an approximate RSSI reading without factory receive calibration.

If an adapter has no reachable status socket, JSON reports `online: false` and an `error` instead of live fields. A confirmed hardware or software radio block also sets `radio_blocked: true`. No matching adapter returns `{"adapters":[]}`.


### Firmware and offline installation

The stock backend needs the kernel’s `mt76x2u` module and its MediaTek `mt7662.bin` and `mt7662_rom_patch.bin` files. Use your distribution’s Linux firmware packages.

The installed rules mark the dongle’s interfaces as unmanaged and identify its radio switch separately for NetworkManager. Xax leaves all kernel radio blocks intact. If the receiver is blocked, run `xax probe` with it connected. For a software block, use only the numeric command it prints for that receiver. The number can change after a replug. The receiver service waits for the block to clear.

The [integrated receiver check](WIFI.md#receiver-isolation) verifies the USB layout and chipset before asking Linux to bind an unclaimed device. Use software pairing on integrated receivers. A failed check leaves the device alone.

Direct USB remains an explicit option for receivers without equivalent Linux support. Supply a local image for each selected model.

```sh
./install.sh --usb-firmware /path/to/02e6.bin --usb-firmware /path/to/091e.bin
```

Xax identifies the model by the [pinned SHA-256 digest](packaging/usb.sha256). Only the selected models use direct USB. Unplug those receivers before running `./install.sh` without these options to return to the stock driver. An ordinary update retains previously managed images without activating them. A clean reinstall or uninstall removes the previous managed files. Keep your own copy of any image you need.

Xax authenticates controllers offline using [pinned issuer keys and individually approved device keys](src/trust/README.md). You don't need to import or download certificates. Xax leaves the system trust store unchanged. Build tools, Cargo dependencies and distribution packages may still need network access.

For an offline installation outside SteamOS, install the dependencies and cache Rust and the Cargo crates first. Then run `CARGO_NET_OFFLINE=true ./install.sh --skip-deps` from the checkout.

## Sleep during play

Xax keeps a wireless controller awake during headset playback, microphone recording and input from attached accessories such as an approved Chatpad. It refreshes that controller’s idle timer at most once a minute while you use the accessory. Leaving an accessory plugged in allows normal automatic shutoff.

To let one controller sleep during accessory use, uncheck **Awake during accessory use** in its tray menu or under **Paired devices**. You can also run `xax keep-awake 1 off` for slot 1. Use `xax keep-awake 1 on` to restore the default. The setting takes effect immediately and stays with the pairing across restarts and slot changes. For an offline controller, replace the slot with its device ID from `xax paired`.

Xax prevents automatic PC sleep while you’re using controller inputs on desktops that honor systemd’s idle lock. It releases the lock after 60 seconds of inactivity or when the last active controller disconnects. You can still suspend manually.

[Controller wake](WIFI.md#wireless-wake) is on by default for compatible original and slim Xbox Wireless Adapters. Leave the adapter in a powered USB port that supports wake. Press the Xbox button on a paired controller to wake the PC from suspend. The light may flash briefly while the controller reconnects.

Continuous listening uses standby power. To disable it, install with `./install.sh --no-native-wake` or use `xax run PORT --no-native-wake` for a manual session. The slim adapter still needs physical wake testing. Integrated receivers do not use the wake listener.

During play, look for **Xax** and **idle** in `systemd-inhibit --list`. For wake issues, check `journalctl -b -u xax-sleep.service -u 'xax@*.service'`.

## Foreground testing

Plug in the adapter and stop the installed service before running a local build.

```sh
cargo build --release --locked
./target/release/xax probe
sudo systemctl stop 'xax@*.service'
sudo ./target/release/xax run
```

Use `run PORT` to select a USB port from `probe`. For direct USB use `run PORT --usb-firmware FILE`. Only this mode accepts `--takeover` to detach a bound driver. The same flags apply to `test-triggers PORT`. Check input with `evtest` or a game. Press Ctrl-C to stop Xax, then replug the adapter to restart the installed service.

For the running Wi-Fi service, use `xax test-triggers` and tap A on a rumble-enabled controller within 30 seconds. For a USB receiver, stop its service, run `sudo ./target/release/xax test-triggers PORT` and tap A when ready. The left trigger should pulse, then the right, with both grips quiet.

## Battery and accessory controls

Run `upower -d` for battery status or `upower --monitor-detail` for updates. The four levels are estimates (5%, 25%, 50% and 85%). Charging is reported separately. Battery reporting and Chatpad input require writable `/dev/uhid`.

Use the Control ID shown by `xax status` as the controller or accessory address. Run `xax control ADDRESS` followed by a command below. For example, `xax control 1234.1.0 capabilities` reads the primary controller's extended command bitmap.

| Command | What it does |
| --- | --- |
| `capabilities` | Read the extended command bitmap in wire order. Xax reuses the current connection's response when available. |
| `serial` | Request the serial number if advertised. This identifier is private. |
| `telemetry` | Request advertised telemetry and list hexadecimal tags with their numeric values. |
| `vendor [HEX_TYPE]` | List the advertised vendor message contracts or read the most recent custom bytes for one upstream type, such as `20` or `26`. |
| `full-power` | Reset the connected wireless device's idle timer once. |
| `reset` | Request a device restart. This interrupts the connection and keeps the pairing. |
| `buttons` | Show the navigation role of each arcade button. The 16-byte arcade layout supports navigation and configured axes. The full layout also reports individual button bits. |
| `wheel` | Show the steering range, current angle, power, pedals, handbrake and shifter connections. |
| `angle DEGREES` | Request a steering angle in the wheel's advertised software range. Read `wheel` again for the actual setting. |
| `leds [INDEX]` | List flight-stick LEDs or inspect one LED's type and limits. |
| `led GAIN [INDEX A B C]...` | Set global brightness and optional per-LED values. RGB LEDs take red, green and blue intensities. |
| `mixer [FIELD VALUE]` | Show headset settings or change a writable field such as `speaker`, `microphone`, `balance`, `sidetone`, `speaker-mute` or `microphone-mute`. |
| `force [AXIS SIGNED_PERMILLE MILLISECONDS]` | List wheel force axes or apply a timed force to one axis. Use zero force to stop it. |
| `power [LEVEL]` | Read or set wheel force-feedback power (0–255). |

For an encrypted Identify connection, run `capabilities` before requesting `serial` or `telemetry` from the controller. Xax sends neither query automatically. Serial numbers, telemetry and vendor data stay out of public status and session logs. When a DLI report contains a full timestamp, `vendor 20` shows the raw counter and its change in device ticks. The driver measures delivery times with the host clock.

## Desktop audio

After five seconds without desktop playback or recording, Xax pauses the wireless audio stream to avoid sending continuous silent packets. The headset stays available in PipeWire. Playing audio or starting a recording resumes the stream automatically. An app that keeps streaming silent samples still counts as playback. The controller’s keep-awake setting leaves this pause unchanged.

If capture starts before the volume report, Xax shows read-only defaults of 50% speaker, 50% balance and 100% microphone until the device reports its settings. After a volume report, `xax status SLOT` flags a microphone as stalled after ten seconds without valid capture while streaming. The device stays connected and the next valid capture clears the warning.

The system service automatically connects headset audio to the active local user on the primary seat (`seat0`). It waits for login and PipeWire startup, closes the streams on logout, and follows user switches within about a second. Select the headset output and microphone in your desktop sound settings.

A foreground `sudo xax run` uses the invoking user’s PipeWire session. To pin the service to one account even when another user is active, run `sudo systemctl edit xax@.service` and add the following, replacing `1000` with that account’s `id -u` output.

```ini
[Service]
Environment=XAX_AUDIO_UID=1000
```

Remove any previous `XAX_AUDIO_UID` setting to resume automatic discovery. After editing, run `sudo systemctl restart 'xax@*.service'`. This briefly disconnects controllers.

## Diagnose a Wi-Fi card or Xbox receiver

Choose **Diagnostics → Run diagnostics…** in the tray or run the following command as your regular user. Select a computer card or an Xbox receiver by number. Wi-Fi mode can stay off.

```sh
xax wifi diagnose
```

Leave the receiver plugged in to test it. For a computer card test, unplug Xbox receivers. Finish playing, leave controllers off until prompted, then choose **1** for a saved controller, **2** for pairing or **3** for a radio-only test. Pairing may replace the controller’s previous association. **Active testing can interrupt Wi-Fi.** Keep another way to reach the computer.

Choose **Diagnostics → Save read-only report…** or add `--report-only` to skip active tests and sudo. Both tray commands save their reports in your home folder.

For a generic Wi-Fi card or USB Wi-Fi adapter, run **`xax wifi calibrate INTERFACE`** in a terminal with one controller. The [calibration guide](TEST.md#calibrate-a-computer-wi-fi-card) compares settings, checks a fresh reconnect and asks before saving a preference. Xbox receivers, MT7922 and Intel PCI `8086:43f0` keep their tested settings.

For a failure during setup, run **`xax wifi diagnose --capture`** or press **c** in the test menu to include a [wireless capture](TEST.md#wireless-capture). Use `--port PORT` from `xax probe` to select a particular receiver. The guide offers a second card for simultaneous observation. If it cannot find one, confirm with **y** to continue locally. Receiver controller tests compare both permitted bands. Direct USB comparison is optional and only observes a session already running with your own firmware. Prefer an idle card. Taking over a connected card requires explicit confirmation and **disconnects Wi-Fi**, which can interrupt SSH or a VPN.

Attach the **`xax-diagnostic-*.jsonl`** report to the issue, even after a failure. You can [review it offline](TEST.md#replay-a-submission) and optionally share the accompanying `.pcap` or `.pcapng` file. Xax prints the local paths and uploads nothing.

## Running the tests

See [TEST.md](TEST.md#running-the-tests) for the automated suite and Linux integration tests. For a local build with a physical adapter, follow the [foreground testing instructions](#foreground-testing).

## License

`Xax` is licensed under [GPL-3.0-only](LICENSE)

```
Copyright (C) 2026 Arcolous

This program is free software: you can redistribute it and/or modify 
it under the terms of the GNU General Public License as published by 
the Free Software Foundation, version 3.  

This program is distributed in the hope that it will be useful,
but WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
GNU General Public License for more details.
```

