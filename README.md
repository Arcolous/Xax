<h1 align="center">
  <img src="assets/xax.svg" alt="Xax" width="312">
</h1>

`Xax` is a Linux userspace driver for Xbox Wireless Controllers and compatible accessories. By default, the original and slim Xbox Wireless Adapters use your distribution’s MediaTek `mt76x2u` firmware. You can also connect controllers through a compatible Wi-Fi card (experimental).

## Features

See [hardware compatibility](#hardware-compatibility) for features and test coverage by device.

- **Input and feedback** — Controller buttons, sticks, triggers and rumble, plus input from compatible accessories and force feedback on supported wheels.
- **LEDs** — Adapter pairing and connection lights, controller startup indicators and adjustable lighting on compatible flight sticks.
- **Battery** — Four estimated charge levels and charging status on devices that report them.
- **Desktop tray** — Pair and rename controllers, check batteries, test rumble, mute headsets and run diagnostics.
- **Desktop audio** — Microphone capture, playback and mixer controls for compatible headsets through PipeWire.
- **Power management** — Xax inhibits automatic sleep during controller use. Paired controllers can wake the PC from suspend on supported [Xbox adapters](WIFI.md#wireless-wake).
- **Share button** — Use the physical Share button on supported controllers.
- **Computer Wi-Fi (experimental)** — [Use a compatible Wi-Fi card](WIFI.md#wi-fi-card-compatibility) for controllers. This is off by default. An Xbox adapter takes priority when plugged in.

[Install](#install) · [Manual installation](#manual-dependency-installation) · [Pairing](#pairing-and-service-management) · [Main controls](#main-controls) · [Foreground testing](#foreground-testing) · [Diagnostics](#diagnose-a-wi-fi-card-or-xbox-receiver)

## Install

For a first install or a switch from direct USB, unplug the Xbox dongle, run `./install.sh` here and reconnect it when installation finishes. A cold replug clears a previous direct USB image and applies the desktop rules from the first USB event. Subsequent stock-driver updates can run with the dongle plugged in.

On **Fedora** and **Ubuntu**, the installer adds missing packages automatically, including the PipeWire tools for headset audio. On Steam Deck, follow the [SteamOS setup](#steamos-setup). On other distributions, install the [system dependencies](#manual-dependency-installation) before running `./install.sh`.

To install the [latest stable release](https://github.com/Arcolous/Xax/releases/latest), open a terminal and run these commands as your regular user.

```sh
git clone -b stable https://github.com/Arcolous/Xax.git &&
cd Xax &&
./install.sh
```

You don't need to install Rust separately. Outside SteamOS, the installer uses your existing Rust and Cargo if they meet the minimum in `Cargo.toml`. If either is missing or too old, it uses Rustup to obtain the required version. If Rustup is also missing, the installer downloads it with `curl` and caches it under `${XDG_CACHE_HOME:-$HOME/.cache}/xax/rust` for future builds.

### Update

Stop any foreground `xax run` and open a terminal in the Xax directory. If you previously cloned `master` or checked out a release tag, run `git fetch origin && git switch stable` once.

To update to the latest stable release, run

```sh
git pull && ./install.sh
```

Repeat any [direct USB](#firmware-and-offline-installation) or `--no-native-wake` options you want to keep. Use `./install.sh --reinstall` for a clean reinstall or `./uninstall.sh` to remove Xax.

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

## Manual dependency installation

Run the commands for your distribution from the Xax directory. `--skip-deps` skips only system package installation.

**Fedora**

```sh
sudo dnf install gcc glibc-devel pkgconf-pkg-config openssl-devel ca-certificates \
    mt7xxx-firmware pipewire-utils libnotify polkit util-linux-core systemd systemd-udev
command -v curl >/dev/null || sudo dnf install curl
./install.sh --skip-deps
```

**Ubuntu**

On releases before 26.04, replace `linux-firmware-mediatek` with `linux-firmware`.

```sh
sudo apt update
sudo apt install build-essential pkg-config libssl-dev ca-certificates curl \
    linux-firmware-mediatek pipewire-bin libnotify-bin pkexec util-linux systemd udev
./install.sh --skip-deps
```

On other distributions, install a C toolchain, `pkg-config`, OpenSSL development headers, CA certificates, `curl`, `flock`, systemd (including `libsystemd.so.0`) and udev. Headset audio requires `pw-cli` with `--monitor` and PipeWire’s `libpipewire-module-pipe-tunnel`. Install `notify-send` with `--action` support for desktop approvals and [`pkexec`](https://polkit.pages.freedesktop.org/polkit/pkexec.1.html) for tray Wi-Fi settings. Then run `./install.sh`.

### Firmware and offline installation

The stock backend needs the kernel’s `mt76x2u` module and its MediaTek `mt7662.bin` and `mt7662_rom_patch.bin` files. Use your distribution’s Linux firmware packages.

Direct USB remains an explicit option for receivers without equivalent Linux support. Supply a local image for each selected model.

```sh
./install.sh --usb-firmware /path/to/02e6.bin --usb-firmware /path/to/091e.bin
```

Xax identifies the model by the [pinned SHA-256 digest](packaging/usb.sha256). Only the selected models use direct USB. Unplug those receivers before running `./install.sh` without these options to return to the stock driver. An ordinary update retains previously managed images without activating them. A clean reinstall or uninstall removes the previous managed files. Keep your own copy of any image you need.

Xax authenticates controllers offline using [pinned issuer keys and individually approved device keys](src/trust/README.md). You don't need to import or download certificates. Xax leaves the system trust store unchanged. Build tools, Cargo dependencies and distribution packages may still need network access.

For an offline installation outside SteamOS, install the dependencies and cache Rust and the Cargo crates first. Then run `CARGO_NET_OFFLINE=true ./install.sh --skip-deps` from the checkout.

## Choose a radio

**USB (default).** Xax starts a service for each supported adapter and stops it on unplug. Use `xax probe` to check the port, bound driver and radio blocks. Leave the dongle’s station disconnected and down. The [udev rules](WIFI.md#receiver-isolation) mark it unmanaged in NetworkManager. For a software block, use the numeric command `xax probe` prints for that receiver. The number can change on replug.

**Computer Wi-Fi (experimental).** Check [card compatibility](WIFI.md#wi-fi-card-compatibility) before enabling the service. **Sharing can interrupt Wi-Fi even after Xax exits.** Keep another connection available. If Xax detects a [receive stall](WIFI.md#checking-the-link), it stops and leaves recovery to your network manager.

| Goal | Command |
| --- | --- |
| Show Wi-Fi options and the current setting | `xax wifi` |
| Use your Wi-Fi card when no dongle is connected | `sudo xax wifi on` |
| Choose a specific card if several are available | `sudo xax wifi on INTERFACE` |
| Check the saved mode and service state | `xax wifi mode` and `xax wifi status` |
| Use the card with or without a Wi-Fi connection (default) | `sudo xax wifi mode shared` |
| Reserve a disconnected card | `sudo xax wifi mode dedicated` |
| Stop and disable the computer-card service | `sudo xax wifi off` |
| Keep a card with its own profile selected for a [foreground session](WIFI.md#foreground-sessions) | `sudo xax wifi run INTERFACE --wifi-only` |

Replace `INTERFACE` with your Wi-Fi card’s name. The [automatic service](WIFI.md#dongle-priority) persists across reboots. With no dongle, `xax probe`, `xax status` and controller commands use the enabled card. Plugging in an Xbox receiver gives it priority.

- **[Shared](WIFI.md#internet-on-the-same-radio)** prefers 5 GHz on the same network, allows a compatible 2.4 GHz connection and needs a temporary move from 6 GHz to 5 GHz. On a disconnected card it runs independently. With Ethernet active, Xax can [pause scans and automatic connections](WIFI.md#background-scans-during-play) during play. Scans and channel changes can interrupt input. Xax keeps an active gamepad open for up to 60 seconds during Wi-Fi transitions.
- **[Dedicated](WIFI.md#reduce-background-scans-on-an-idle-radio)** waits for a disconnected card. Xax pauses scans and automatic connections with NetworkManager and `nmcli` 1.58 or later. Use another interface for internet access.

## Pairing and service management

For computer Wi-Fi, check that `xax wifi status` shows `shared` or `dedicated`. When a single Xax profile has saved devices, the service reuses it. Pairing, unpairing and preference changes also apply when that receiver returns. Without a previous profile, Xax uses the card’s own identity.

1. Run `xax pair` or press the adapter’s pairing button. The original dongle blinks while the 60-second pairing window is open. Use `xax status --watch` on any model.
2. Turn on the controller and hold its pairing button until the Xbox light flashes rapidly. Check for an [approval request](#uncertified-devices) if the device has an unfamiliar issuer. Repeat both steps for each new controller.
3. To reconnect a paired controller, press the Xbox button.

**For [pairing on a Wi-Fi card](WIFI.md#pair-and-check-input), start with `xax pair --wait` and the pad off.** Power it on normally, then hold sync until the light flashes rapidly. You can press sync whether or not Xax prints `Prepared a directed reply`. Leave the command running and follow the latest instruction in the terminal or tray.

- **Controller address learned** or **Restart the same controller** means turn it off and back on immediately, then hold sync until the light flashes rapidly.
- **Hold sync again on the same controller** means leave it on, or turn it on if needed, then hold sync until the light flashes rapidly. Finish before the countdown ends.

Plain `xax pair` returns immediately. `xax pair --wait` prints the device name and slot once connected. Only one command can wait per adapter. A device response closes the window and verification can take another 60 seconds. If a saved controller drops during encryption setup, leave it on so it can reconnect within that period.

To cancel an unfinished invitation, run `xax pair --stop`. Already paired devices stay paired. With multiple adapters, append `--port PORT` to both commands using the port from `xax probe`, for example `xax pair --stop --port 1-3`.

### Uncertified devices

If the tray shows **Review pairing**, approve only a device you trust and started pairing yourself. You can also use the desktop notification or the one-time `xax approve` or `xax deny` command shown by `xax status`.

**Review Chatpad** requests separate permission to type and send keyboard shortcuts. Denying it leaves the controller usable. To change your choice on a user-approved device, open **Chatpad → Allow keyboard input**. In a read-only session the choice lasts only for that connection.

## Main controls

Slots (1–16) can change on reconnect. To unpair an offline or pending device, use the 12-digit hexadecimal ID from the first column of `xax paired`. With multiple adapters, use `--port PORT` to select the adapter.

| Task | Example |
| --- | --- |
| Check the CLI version and available commands | `xax --version`, `xax --help` |
| Find receivers, drivers and radio blocks | `xax probe` |
| See devices, event numbers, batteries and control IDs | `xax status` |
| List saved names, device IDs and current slots | `xax paired` |
| Locate the controller in slot 1 | `xax identify 1` |
| Set or clear a nickname | `xax rename 1 "Living Room"`, `xax rename 1 --clear` |
| Test vibration | `xax test-rumble 1` |
| Disable rumble for one controller or globally | `xax rumble 1 off`, `xax rumble off` (use `on` to restore) |
| Turn off a controller and keep it paired | `xax power-off 1` |
| Disconnect and forget a controller | `xax unpair 1`, `xax unpair DEVICE_ID` |
| List services | `systemctl list-units 'xax@*.service' 'xax-wifi@*.service'` |
| Follow the driver log | `journalctl -b -f -u 'xax@*.service' -u 'xax-wifi@*.service'` |

Unpairing asks only the selected gamepad to turn off. If its light stays on or keeps flashing, hold the Xbox button until the light goes out.

### Desktop tray

The Xax icon starts at desktop login. Its badge counts connected controllers. Choose **Hide tray icon** to hide it across logins and run `xax tray show` to restore it.

- Select a controller to identify it, test rumble or turn it off. **Details** shows signal strength, channel and live input and wake rates. With more than four devices on an adapter, open **Connected devices** first.
- **Paired devices** lists saved controllers even when they’re off. **Rename…** and **Clear nickname** update the tray immediately and the Linux input name on reconnect.
- **Headset** lets you mute the microphone or speakers. Some models only support physical controls.
- **Wi-Fi** controls the card and sharing mode. **Diagnostics** shows versions, opens **Live status…** and offers [guided tests or a read-only report](#diagnose-a-wi-fi-card-or-xbox-receiver).

### Live device status

Run `xax status` as your regular user. It reads the running driver without claiming the adapter. Each USB port or `wifi:INTERFACE` shows the active transport, pairing countdown and connected count. Devices still authenticating appear separately. Accessories appear under their parent device.

| Command | Output |
| --- | --- |
| `xax status 2` | Device details, wireless history and USB diagnostics for slot 2 on each adapter. |
| `xax status --port 1-3 2` | Slot 2 on USB port `1-3` only. |
| `xax status --watch` | Refresh about once a second until Ctrl-C, including adapter changes. |
| `xax status --json` | One JSON object with an `adapters` array. |
| `xax status --watch --json` | One complete JSON object per line for scripts. |

`Starting` means Xax is waiting for the controller to confirm it is active. A connected gamepad can show zero input reports at rest. Move a stick to check delivery. See [polling, report gaps and driver delay](WIFI.md#check-polling-and-input-rates) for interpreting timing and disconnect history.

Use `xax --version` for the CLI and `xax status SLOT` for the running driver. JSON includes `driver_version` when available and flags a known difference with `version_mismatch`. If the card service is waiting, `xax wifi status` and the tray show why.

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

For a computer card, [stop its service before starting a manual session](WIFI.md#foreground-sessions). Append `--port wifi:INTERFACE` to controller commands in a second terminal.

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

For encrypted Identify connections, run `capabilities` before `serial` or `telemetry`. These queries are opt-in. Xax keeps serial numbers, telemetry and vendor data out of public status and session logs.

## Desktop audio

The system service automatically connects headset audio to the active local user on the primary seat (`seat0`). It waits for login and PipeWire startup, closes the streams on logout, and follows user switches within about a second. Select the headset output and microphone in your desktop sound settings.

After five seconds without desktop playback or recording, Xax pauses the wireless stream. The headset stays available in PipeWire and resumes automatically. Streaming silent samples still counts as playback. After the first volume report, `xax status SLOT` flags a microphone stall after ten seconds without valid capture while streaming.

A foreground `sudo xax run` uses the invoking user’s PipeWire session. To pin the service to one account even when another user is active, run `sudo systemctl edit xax@.service` and add the following, replacing `1000` with that account’s `id -u` output.

```ini
[Service]
Environment=XAX_AUDIO_UID=1000
```

Remove any previous `XAX_AUDIO_UID` setting to resume automatic discovery. After editing, run `sudo systemctl restart 'xax@*.service'`. This briefly disconnects controllers.

## Sleep during play

Headset playback, microphone recording and input from an approved Chatpad keep the controller awake. Simply leaving an accessory plugged in allows normal shutoff.

To let one controller sleep during accessory use, uncheck **Awake during accessory use** in its tray menu or under **Paired devices**. You can also run `xax keep-awake 1 off` for slot 1. Use `xax keep-awake 1 on` to restore the default. The setting takes effect immediately and stays with the pairing across restarts and slot changes. For an offline controller, replace the slot with its device ID from `xax paired`.

Xax prevents automatic PC sleep while you’re using controller inputs on desktops that honor systemd’s idle lock. It releases the lock after 60 seconds of inactivity or when the last active controller disconnects. You can still suspend manually.

[Controller wake](WIFI.md#wireless-wake) is on by default for compatible original and slim Xbox Wireless Adapters. Leave the adapter in a powered USB port that supports wake. Press the Xbox button on a paired controller to wake the PC from suspend. The light may flash briefly while the controller reconnects.

Continuous listening uses standby power. To disable it, install with `./install.sh --no-native-wake` or use `xax run PORT --no-native-wake` for a manual session. The slim adapter still needs physical wake testing. Integrated receivers do not use the wake listener.

During play, look for **Xax** and **idle** in `systemd-inhibit --list`. For wake issues, check `journalctl -b -u xax-sleep.service -u 'xax@*.service'`.

## Diagnose a Wi-Fi card or Xbox receiver

Choose **Diagnostics → Run diagnostics…** in the tray or run the following command as your regular user. Select a computer card or an Xbox receiver by number. Wi-Fi mode can stay off.

```sh
xax wifi diagnose
```

Leave the receiver plugged in to test it. For a computer card test, unplug Xbox receivers. Finish playing, leave controllers off until prompted, then choose **1** for a saved controller, **2** for pairing or **3** for a radio-only test. Pairing may replace the controller’s previous association. **Active testing can interrupt Wi-Fi.** Keep another way to reach the computer.

Choose **Diagnostics → Save read-only report…** or run `xax wifi diagnose --report-only` to skip active tests and sudo. Both tray commands save their reports in your home folder.

For a generic Wi-Fi card or USB Wi-Fi adapter, run **`xax wifi calibrate INTERFACE`** in a terminal with one controller. The [calibration guide](TEST.md#calibrate-a-computer-wi-fi-card) compares settings, checks a fresh reconnect and asks before saving a preference. Xbox receivers, MT7922 and Intel PCI `8086:43f0` keep their tested settings.

For a failure during setup, run **`xax wifi diagnose --capture`** or press **c** in the test menu to include a [wireless capture](TEST.md#wireless-capture). Use `--port PORT` from `xax probe` to select a particular receiver. The guide offers a second card for simultaneous observation. If it cannot find one, confirm with **y** to continue locally. Receiver controller tests compare both permitted bands. Direct USB comparison is optional and only observes a session already running with your own firmware. Prefer an idle card. Taking over a connected card requires explicit confirmation and **disconnects Wi-Fi**, which can interrupt SSH or a VPN.

[Review the report offline](TEST.md#replay-a-submission) with `xax wifi replay FILE`. Zip the **`xax-diagnostic-*.jsonl`** report and attach it to the issue, even after a failure. You can also share the accompanying `.pcap` or `.pcapng` file after [checking its contents](TEST.md#wireless-capture). Xax prints the local paths and uploads nothing.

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

