<h1 align="center">
  <img src="assets/xax.svg" alt="Xax" width="312">
</h1>

Xax is a Linux userspace driver for the Microsoft Xbox Wireless Adapter. It connects Xbox controllers to Linux games through `uinput` and sends rumble back to the controller. It uses standard Linux USB and input interfaces and is intended to work across distributions.

## Features

Xax supports wireless pairing, encrypted reconnects and local multiplayer. Available features depend on the device. See the [hardware checklist](#hardware-checklist) for tested models.

- **Input and feedback** — Controller buttons, sticks, triggers and rumble, plus input from compatible accessories and force feedback on supported wheels.
- **LEDs** — Adapter pairing and connection lights, controller startup indicators and adjustable lighting on compatible flight sticks.
- **Battery** — Four estimated charge levels and charging status on devices that report them.
- **Audio** — Microphone capture, playback and mixer controls for compatible headsets through PipeWire. Physical headset testing is pending.
- **Power management** — Xax inhibits automatic sleep during controller use. It arms wireless wake before systemd suspend and restarts the radio after resume. An original Xbox One controller and adapter woke a PC from deep sleep with the Xbox button and delivered fresh input after reconnecting. Other systems need a wake-capable USB port and platform.

## Install

On Linux with systemd and udev, open a terminal and run these commands as your regular user. On Steam Deck, follow the [SteamOS setup](#steamos-setup) below.

```sh
git clone https://github.com/Arcolous/Xax.git
cd Xax
./install.sh
```

The installer uses `sudo` for system changes. On **Fedora** and **Ubuntu**, it installs missing packages automatically, including the PipeWire tools for headset audio. On other distributions except SteamOS, install the [system dependencies](#manual-dependency-installation) before running `./install.sh`.

If you already have a checkout, stop any foreground `xax run` and run `git pull` followed by `./install.sh` from the Xax directory.

You don't need to install Rust separately. Outside SteamOS, the installer uses your existing Rust and Cargo if they meet the minimum in `Cargo.toml`. If either is missing or too old, it uses Rustup to obtain the required version. If Rustup is also missing, the installer downloads it with `curl` and caches it under `${XDG_CACHE_HOME:-$HOME/.cache}/xax/rust` for future builds.

### SteamOS setup

Steam Deck support is experimental. You’ll need an internet connection for installation.

1. Switch to **Desktop Mode** and open Konsole.
2. If you haven’t set a password for `sudo`, run `passwd`.
3. Run the three commands under [Install](#install) as your regular user.
4. Connect the Xbox Wireless Adapter through a USB-C adapter or dock. Press the adapter’s pairing button, then hold the controller’s pairing button until the light stays on.
5. Return to Gaming Mode and check **Settings → Controller**.

To check the adapter in Konsole, run `/var/lib/xax/xax probe`. Use `/var/lib/xax/xax` in place of `xax` throughout this guide.

Xax should survive normal SteamOS updates. If you installed an earlier version, run `./install.sh` once from the latest source before your next SteamOS update.

### Manual dependency installation

To manage system packages yourself, run the commands for your distribution from the source directory. The `--skip-deps` flag skips only system package installation. Rust setup, the build, firmware downloads and service installation still run.

**Fedora**

```sh
sudo dnf install gcc glibc-devel pkgconf-pkg-config openssl-devel ca-certificates \
    bsdtar pipewire-utils util-linux-core systemd systemd-udev
command -v curl >/dev/null || sudo dnf install curl
./install.sh --skip-deps
```

**Ubuntu**

Ubuntu provides `libarchive-tools` in Universe. If you disabled that repository, re-enable it with `sudo add-apt-repository universe` before running either installation method.

```sh
sudo apt update
sudo apt install build-essential pkg-config libssl-dev ca-certificates curl \
    libarchive-tools pipewire-bin util-linux systemd udev
./install.sh --skip-deps
```

On other distributions, install a C toolchain, `pkg-config`, OpenSSL development headers, CA certificates, `curl`, `bsdtar`, `flock`, systemd and udev. Install `pw-cat` for headset audio. Then run `./install.sh`.

### Firmware and service setup

The installer uses `sudo` for the system changes. The paths below apply outside SteamOS. It keeps verified images for all four supported adapter IDs under `/usr/lib/firmware/xax/`. For missing or damaged images, it uses `curl` and `bsdtar` (libarchive) to download Microsoft's driver packages and checks each extracted image against its pinned SHA-256.

The installer also obtains the public accessory certificates and issuer key from Microsoft. It checks the source files and the assembled bundle against pinned SHA-256 digests, then stores the bundle at `/usr/local/share/xax/xax-trust.pem`. The driver checks that digest again before claiming the adapter. The installed bundle works offline. Upgrades reuse an intact copy. The extraction script uses Bash, curl and GNU coreutils. [Microsoft sources and checks](packaging/fetch-trust.sh)

For an offline installation outside SteamOS, use `./install.sh --skip-deps` with the required Rust toolchain and Cargo crates already cached. Prepare the verified trust bundle in the checkout on a connected machine and provision the catalog firmware and build dependencies locally. The foreground driver can also use the local bundle when the installed copy is absent. Without either copy, it fetches the bundle for that process. A damaged installed copy fails verification. Rerun the installer to repair it.

```sh
mkdir -p .xax-local
bash packaging/fetch-trust.sh > .xax-local/trust.tmp && mv .xax-local/trust.tmp .xax-local/xax-trust.pem
```

Each connected dongle gets its own system service. Plug it into any USB port, including before boot or login. Unplugging stops that instance. Startup and resume scan for previously paired controllers with pairing closed. Press the dongle's button to open pairing for up to 60 seconds, then hold the controller's pairing button. The window closes after the first pairing request. The light blinks during pairing and turns solid when connected. Wake a paired controller with the Xbox button.

| To | Run |
| --- | --- |
| Update from the current source tree and restart connected adapters | `./install.sh` |
| Remove the installed copy and reinstall from the current source tree | `./install.sh --reinstall` |
| Stop the services and remove Xax | `./uninstall.sh` |
| List connected adapters and check their firmware | `xax probe` |
| See active services | `systemctl list-units 'xax@*.service'` |
| Follow the driver log | `journalctl -b -f -u 'xax@*.service'` |

Both install modes prepare the release before replacing the running driver. An update briefly disconnects active controllers. Outside SteamOS, Xax installs its executable, systemd units, udev rule and USB module aliases under `/usr/local`. The uninstaller uses `/var/lib/xax/installed-files` to remove those files and its verified Microsoft firmware. It preserves firmware that was present before installation and unrelated administrator settings in `/etc`. After uninstalling, replug the dongle to let Linux probe it with the system's normal configuration.

## Sleep during play

Xax asks systemd-logind to block idle actions while you use a controller. You can still manually suspend or hibernate the PC at any time. Buttons, the D-pad, sticks and triggers outside their dead zones, and movement on supported accessory axes count as activity. A connected controller at rest, battery updates and rumble alone do not keep the PC awake.

Each adapter shares one lock across its controllers. Xax releases it after 60 seconds without activity or when the last active controller disconnects. Desktop power managers that handle automatic sleep independently must honor logind’s idle inhibitor for this to work.

Run `systemd-inhibit --list` during play and look for **Xax** with `idle` in the **WHAT** column. If `systemd-inhibit`, `cat` or logind is unavailable, input continues working and Xax retries during use.

## Hardware checklist

Checked entries include physical tests of the earlier driver. A subsequent run of the installed driver on the original adapter and controller also delivered encrypted input and published a battery reading to Linux. Unchecked entries still need physical verification.

### Wireless adapters

- [x] Original Xbox Wireless Adapter (`045e:02e6`) — cold start, pairing button and light, and reconnect after moving the dongle to another USB port.
- [-] Xbox Wireless Adapter v2 (slim, model 1790, `045e:02fe`) — implemented and tested with simulated USB transfers and a Windows capture. Physical verification is pending. [Slim adapter test coverage](PLAN.md#slim-wireless-adapter)
- [ ] Integrated Xbox Wireless receiver (`045e:02f9`)
- [ ] Integrated Xbox Wireless receiver (`045e:091e`)

### Controllers and gamepads

- [x] Original Xbox One Wireless Controller (`045e:02d1`) — button presses and stick movement in Linux, encrypted reconnects, and separate rumble in each grip and trigger.
- [ ] Revised Xbox One Wireless Controller (model 1697)
- [-] Xbox One S Wireless Controller (model 1708) - Simulated Tests, needs an actual hardware test.
- [-] Xbox Elite Wireless Controller - Simulated Tests, needs an actual hardware test.
- [-] Xbox Elite Wireless Controller Series 2 - Simulated Tests, needs an actual hardware test.
- [-] Xbox Wireless Controller for Series X|S - Simulated Tests, needs an actual hardware test.
- [ ] Xbox Adaptive Controller
- [ ] Third-party gamepads that connect through Xbox Wireless

### Accessories

- [ ] Xbox One Chatpad — type while the controller is in use.
- [ ] Xbox One Chat Headset — check earpiece audio, microphone and mute.
- [ ] Xbox One Stereo Headset Adapter with a headset — check playback, microphone, volume and game/chat balance.
- [ ] Racing wheel and pedals — check steering, pedals and force feedback.
- [ ] Flight stick — check axes, buttons and LEDs.
- [ ] Arcade stick — check directions, buttons and rumble where available.
- [ ] Navigation controller — check directional input, buttons and Guide.

## Foreground testing

To test a local build, plug in the adapter and stop its installed service first with `sudo systemctl stop 'xax@*.service'`.

```sh
cargo build --release --locked
./target/release/xax probe
sudo ./target/release/xax run
```

At startup the driver verifies the installed firmware for the connected adapter. If the image is missing or damaged, it downloads and verifies a fresh copy for that session. Running `./install.sh` restores the on-disk copy for offline use.

The foreground driver waits for one dongle on any USB port. To pin it to a port, pass the port shown by `probe` to `xax run PORT`. The driver needs read/write access to the adapter's USB device and `/dev/uinput`. Use `evtest` or a game to check input. Press Ctrl-C to stop the foreground driver. Replug the dongle to resume the installed service.

If `probe` shows a kernel driver bound to the adapter, use `xax run --takeover`. The installed service does this automatically. Xax detaches the driver only from interface zero of the verified Xbox adapter and asks Linux to reattach a kernel driver when it releases the interface.

## Battery and accessory controls

Xax reads the capabilities each device advertises through Microsoft's Gaming Input Protocol (GIP). Depending on the device, it can expose extra buttons, wheel force feedback, flight-stick LEDs, a Chatpad keyboard or headset audio. For GIP v2, Xax verifies the controller credential, signed session key and Finished transcript proof before installing the wireless encryption key. Input starts after the adapter enables encryption. Xbox One S and Elite Series 2 have Windows capture replays. The offline tests also exercise Series X|S Share reports with independently constructed metadata. Live v2 pairing and reconnects still need hardware. [GIP v2 test details](PLAN.md#more-controllers-and-accessories)

Device names in the terminal, input devices, headset audio and battery panel come from the endpoint’s GIP identity. Xax recognizes common Xbox controllers, Chatpads and headsets directly. For other devices with their own IDs it queries the local udev hardware database. An unidentified device appears with its advertised class and vendor/product IDs. Terminal messages also include the wireless slot and endpoint index so two identical devices can be told apart.

- **Battery** — Run `upower -d` to see the reported level or `upower --monitor-detail` to watch for changes. The controller reports four battery levels. Xax displays them as estimates of 5% (critically low), 25% (low), 50% (medium) and 85% (near full or full). Charging is reported separately. Desktop reporting needs writable `/dev/uhid` and kernel HID battery support.
- **Chatpad** — Xax uses `/dev/uhid` to register the keyboard described by the accessory.
- **Audio** — Select the headset’s output for playback and its microphone for recording in your desktop sound settings. The names include the wireless slot and endpoint. Xax uses `pw-cat` and exposes each direction the headset supports. [Desktop audio setup](#desktop-audio)
- **Rumble** — Games use Linux force feedback. To feel each trigger motor separately, stop the driver and run `xax test-triggers PORT` with the USB port from `probe`. When the controller is ready, tap A. You should feel the left trigger pulse, then the right, with both grips quiet.

For accessories with adjustable settings, the driver prints an address. Run `xax control ADDRESS` followed by one of these commands, as the same user running the driver. For the installed service, read the address from the journal and use `sudo xax control ADDRESS`.

| Command | What it does |
| --- | --- |
| `leds [INDEX]` | List flight-stick LEDs or inspect one LED's type and limits. |
| `led GAIN [INDEX A B C]...` | Set global brightness and optional per-LED values. RGB LEDs take red, green and blue intensities. |
| `mixer [FIELD VALUE]` | Show headset settings or change a writable field such as `speaker`, `microphone`, `balance`, `sidetone`, `speaker-mute` or `microphone-mute`. |
| `force [AXIS SIGNED_PERMILLE MILLISECONDS]` | List wheel force axes or apply a timed force to one axis. Use zero force to stop it. |
| `power [LEVEL]` | Read or set wheel force-feedback power (0–255). |

## Desktop audio

The Fedora and Ubuntu installer includes `pw-cat`. On other distributions, install the PipeWire tools providing it. A foreground `sudo xax run` started from your desktop account sends headset audio to that account’s PipeWire session. The audio helpers run as the desktop user. The driver retries the connection when PipeWire restarts.

For the installed system service, choose the desktop account that should receive headset audio. Run `id -u` as that user, then use `sudo systemctl edit xax@.service` and enter the following, replacing `1000` with the numeric UID. The override exposes the PipeWire runtime socket while keeping home directories hidden.

```ini
[Service]
Environment=XAX_AUDIO_UID=1000
ProtectHome=read-only
InaccessiblePaths=-/home -/root
```

Apply the override with `sudo systemctl restart 'xax@*.service'`. This briefly disconnects controllers on active adapters. Headset nodes appear in the selected account’s PipeWire session after the wireless link is encrypted.

## Running the tests

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

Run `cargo test --release --locked synthetic_slim` to test the slim adapter’s firmware upload, warm restart, pairing, reconnect and per-controller radio commands without hardware.

Run `cargo test --release --locked synthetic_v2` to exercise the v2 handshake and encrypted controller input without an adapter. [Profiles and fixture sources](PLAN.md#synthetic-v2-controllers)

With the installed or local Microsoft trust bundle, run `cargo test --locked pinned_bundle_contains_expected_issuers -- --ignored` to verify the issuer signatures and public key.

Run `bash tests/dependencies.sh` and `bash tests/toolchain.sh` to check system package and Rust selection without network access or root privileges.

Run `bash tests/installation.sh` to exercise installation, updates, clean reinstalls and removal in a disposable filesystem. This test uses Bubblewrap, `bsdtar` and `rsync`. It simulates two successive SteamOS configuration migrations.

Run `bash tests/headset-audio.sh` to check microphone capture, speaker playback and mixer messages without a headset, adapter or desktop session. It starts a private PipeWire graph with WirePlumber’s policy-only profile, links the virtual microphone to the virtual speakers, checks mono samples and stereo channel order, and repeats after an audio helper exits. It needs PipeWire, `pw-cat`, `pw-link`, WirePlumber 0.5 or later and `dbus-daemon`. The default Rust suite also checks the GIP packet bytes, asymmetric capture/playback rates, flow control, partial reads and routing to the adapter’s audio queue.

To exercise virtual input, battery and audio devices on Linux, run the following as a user with access to `/dev/uinput`, `/dev/uhid`, the input event devices and a PipeWire session. The tests use `upower`, `pw-cat` and `pw-link`.

```sh
cargo test --locked linux_ -- --ignored
```

The default suite simulates suspend with wireless wake enabled and disabled, firmware loss during sleep and controller reconnect after resume. The installed udev rule enables USB wake on supported adapters that expose the setting. To check a physical system, install the updated driver, pair a controller, move a stick and manually suspend the PC while the Xax idle inhibitor is active. Once it is asleep, press the Xbox button. Verify that the PC wakes and a game receives fresh input without pairing again. If the PC stays asleep, wake it with its power button and check reconnect separately. The log below shows whether Xax armed the radio. The USB port and platform must also support wake from the selected sleep state. [Linux USB power management](https://docs.kernel.org/driver-api/usb/power-management.html#what-is-remote-wakeup)

```sh
journalctl -b -u xax-sleep.service -u 'xax@*.service'
```

To test a warm restart on hardware, stop the driver, leave the dongle plugged in with its firmware running, and wake a paired controller. Replace `PORT` below with the USB port from `probe`. Move a stick during each cycle so the test receives fresh input.

```sh
XAX_TEST_PORT=PORT cargo test --release --locked --test warm_restart -- --ignored --nocapture
```

## Continuous integration and releases

[CI](https://github.com/Arcolous/Xax/actions/workflows/ci.yml) runs on branch pushes and pull requests. It checks formatting, Clippy, shell scripts, workflow syntax, licensing, debug and release tests on native x86-64 and ARM64 runners, Fedora builds and private PipeWire audio, systemd and udev configuration, and simulated installation and SteamOS migrations. Pushes and manual runs keep commit-specific downloads for 14 days. The x86-64 artifact also contains the source archive.

RustSec checks both lockfiles daily and on dependency changes. A nightly five-minute fuzz run exercises the wireless, GIP and metadata parsers and saves failing inputs. Dependabot checks weekly for Cargo and GitHub Actions updates. A separate weekly job downloads and verifies the Microsoft firmware and trust inputs. Those files stay out of release archives.

To prepare a release, push a tag matching the package version in `Cargo.toml`, such as `v0.1.0`. The [release workflow](https://github.com/Arcolous/Xax/actions/workflows/release.yml) runs CI and the dependency audit, then creates a **draft** with all nine archives and `SHA256SUMS`. Tags such as `v0.2.0-rc.1` require the corresponding prerelease version in Cargo and mark the draft as a prerelease. Review the draft and publish it on GitHub when ready.

## License and sources

Xax is licensed under [GPL-3.0-only](LICENSE) and comes without warranty. The installer places the project license under `/usr/local/share/licenses/xax/` or `/var/lib/xax/` on SteamOS.
