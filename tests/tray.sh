#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Exercise the desktop protocol and real CLI with a private bus, USB tree and
# abstract socket namespace. No running Xax service or desktop is involved.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
# Keep the private GET_INTERFACE fixture out of normal CLI builds.
cargo rustc --locked --config 'profile.simulated.inherits="dev"' --profile simulated --bin xax -- --cfg xax_simulated_station
# Simulate authorization only inside the private mount namespace.
auth=$(mktemp)
trap 'rm -f -- "$auth"' EXIT
cat > "$auth" <<'AUTH'
#!/bin/bash
set -eu
[[ $1 == --disable-internal-agent && $2 == /usr/local/bin/xax && $3 == wifi ]]
shift
echo "$*" >> /tmp/authorized
[[ ! -e /tmp/cancel ]] || exit 126
exec "$@"
AUTH
chmod +x "$auth"
bwrap --unshare-user --uid 1000 --gid 1000 --unshare-net --unshare-pid --die-with-parent \
    --ro-bind / / --proc /proc --dev /dev --tmpfs /sys --tmpfs /run --tmpfs /tmp \
    --tmpfs /var/lib --tmpfs /usr/local --ro-bind "$auth" /usr/bin/pkexec \
    --tmpfs /etc/systemd/system --ro-bind "$PWD/target/simulated/xax" /tmp/build --ro-bind "$PWD/tests/wifi_station.py" /tmp/wifi_station.py \
    --unsetenv XDG_RUNTIME_DIR --setenv HOME /tmp --setenv XDG_CONFIG_HOME /tmp/config --chdir /tmp \
    -- dbus-run-session -- /usr/bin/python3 - <<'PY'
import dbus, dbus.service, dbus.mainloop.glib
from wifi_station import station as interface
import json, os, pty, select, shutil, socket, subprocess, threading, time
from gi.repository import GLib
from pathlib import Path

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
watcher_name = "org.kde.StatusNotifierWatcher"
sni = "org.kde.StatusNotifierItem"
registrations = []
settings = "org.freedesktop.portal.Settings"
appearance = "org.freedesktop.appearance"

class Portal(dbus.service.Object):
    @dbus.service.method(settings, "ss", "v")
    def ReadOne(self, namespace, key):
        assert (namespace, key) == (appearance, "color-scheme")
        return dbus.UInt32(2, variant_level=1)

    @dbus.service.signal(settings, "ssv")
    def SettingChanged(self, namespace, key, value):
        pass

portal = Portal(dbus.service.BusName("org.freedesktop.portal.Desktop", bus=bus),
                "/org/freedesktop/portal/desktop")

class Watcher(dbus.service.Object):
    @dbus.service.method(watcher_name, "s", "")
    def RegisterStatusNotifierItem(self, service):
        registrations.append(service)

    @dbus.service.method(dbus.PROPERTIES_IFACE, "ss", "v")
    def Get(self, interface, name):
        assert (interface, name) == (watcher_name, "IsStatusNotifierHostRegistered")
        return dbus.Boolean(True)

def wait_for(check):
    deadline = time.monotonic() + 6
    while not check():
        assert time.monotonic() < deadline, "tray did not update"
        GLib.MainContext.default().iteration(False)
        time.sleep(0.025)

def tray(*args):
    return subprocess.check_output(["./xax", "tray", *args], text=True, timeout=4)

# Only this test's fake service updates the isolated enablement links.
wants = Path("/etc/systemd/system/multi-user.target.wants")
wants.mkdir()
Path("/var/lib/xax").mkdir()
Path("/var/lib/xax/installed-files").write_text("/usr/local/bin/xax\n")
Path("/usr/local/bin").mkdir()
Path("/usr/local/bin/xax").symlink_to("/tmp/build")
systemctl = Path("/usr/local/bin/systemctl")
systemctl.write_text("""#!/bin/bash
set -eu
cd /etc/systemd/system/multi-user.target.wants
case "$1" in
  enable|disable)
    instance=${3#xax-wifi@}
    for dir in . "../sys-subsystem-net-devices-${instance%.service}.device.wants"; do
      if [[ $1 == enable ]]; then
        mkdir -p "$dir"
        ln -s ../xax-wifi@.service "$dir/$3"
      else
        unlink "$dir/$3"
      fi
    done ;;
  is-active) echo active ;;
  try-restart) test -L "$2" ;;
  *) exit 1 ;;
esac
""")
systemctl.chmod(0o755)
# Record argv in place of a GUI and stay attached until the test releases it.
terminal = Path("/usr/local/bin/xdg-terminal-exec")
terminal.write_text("""#!/bin/bash
set -eu
printf '%s\\n' "$@" > /tmp/terminal
while [[ ! -e /tmp/close-terminal ]]; do sleep 0.1; done
""")
terminal.chmod(0o755)
dialog = Path("/usr/local/bin/zenity")
dialog.write_text("""#!/bin/bash
set -eu
printf '%s\\n' "$@" > /tmp/dialog
while [[ ! -e /tmp/name ]]; do sleep 0.05; done
[[ -s /tmp/name ]] || exit 1
cat /tmp/name
""")
dialog.chmod(0o755)
os.environ["XDG_CURRENT_DESKTOP"] = "GNOME"
os.environ["PATH"] = "/usr/local/bin:/usr/bin"
station = Path("/sys/class/net/wl0")
(station / "phy80211/device").mkdir(parents=True)
(station / "type").write_text("1")
(station / "phy80211/macaddress").write_text("02:11:22:33:44:55")
(station / "carrier").write_text("0")
interface("wl0", 0, 12)
usb = Path("/sys/bus/usb/devices")
usb.mkdir(parents=True)
shutil.copyfile("build", "xax")
Path("xax").chmod(0o755)
assert "enabled" in tray("status")
process = subprocess.Popen(["./xax", "tray"])
# A panel that starts after XDG autostart still receives the item.
time.sleep(0.2)
watcher = Watcher(dbus.service.BusName(watcher_name, bus=bus), "/StatusNotifierWatcher")
wait_for(lambda: registrations)
item = bus.get_object(registrations[0], "/StatusNotifierItem")
props = dbus.Interface(item, dbus.PROPERTIES_IFACE)
assert props.Get(sni, "Id") == "xax" and props.Get(sni, "ItemIsMenu")
assert props.Get(sni, "Category") == "Hardware"
menu = dbus.Interface(bus.get_object(registrations[0], props.Get(sni, "Menu")), "com.canonical.dbusmenu")

def layout():
    def walk(node, path):
        i, props, children = node
        if i:
            label = str(props.get("label", ""))
            assert len(label) <= 48 and len(label.splitlines()) <= 1, label
            path += (label,)
            yield path, (i, props)
        for child in children:
            yield from walk(child, path)
    return dict(walk(menu.GetLayout(0, -1, [], byte_arrays=True)[1], ()))

def menu_icon(rows, *path):
    data = bytes(rows[path][1]["icon-data"])
    assert data.startswith(b"\x89PNG\r\n\x1a\n"), path
    return data

def click(*path):
    i, props = layout()[path]
    assert props.get("enabled", True), path
    menu.Event(i, "clicked", dbus.Int32(0, variant_level=1), 0)

def icon():
    images = props.Get(sni, "IconPixmap", byte_arrays=True)
    assert [w for w, _, _ in images] == [16, 20, 22, 24, 28, 32, 40, 48, 64]
    assert all(w == h and len(pixels) == 4 * w * h for w, h, pixels in images)
    return {int(w): bytes(pixels) for w, _, pixels in images}

def shell():
    offset = (10 * 32 + 12) * 4
    return icon()[32][offset:offset+4]

def led(images):
    offset = (10 * 32 + 15) * 4
    return images[32][offset:offset+4]

# The portal starts in light mode. Its live signals must update the icon
# independently of the driver, without re-registering the item.
wait_for(lambda: shell() == bytes.fromhex("ff253349"))
empty_light = icon()
assert led(empty_light) == bytes.fromhex("ff26d575")
light_wifi = menu_icon(layout(), "Wi-Fi")
# Panels rely on NewIcon even when they read the pixmap during an update.
icon_changed = threading.Event()
item.connect_to_signal("NewIcon", icon_changed.set, dbus_interface=sni)
portal.SettingChanged(appearance, "color-scheme", dbus.UInt32(1))
wait_for(lambda: shell() == bytes.fromhex("fff0f6ff") and icon_changed.is_set())
empty = icon()
assert led(empty) == bytes.fromhex("ff53f594")
assert all(empty[size] != empty_light[size] for size in empty)
dark_wifi = menu_icon(layout(), "Wi-Fi")
assert dark_wifi != light_wifi
icon_changed.clear()
assert ("Xax  ·  No adapter detected",) in layout()
assert not tray()  # A second launch exits without registering another icon.

def driver(server, state, requests):
    while True:
        peer, _ = server.accept()
        with peer:
            command = peer.makefile().read()
            if command == "controllers":
                peer.sendall(b"OK " + json.dumps(state).encode())
            else:
                requests.append(command)
                peer.sendall(b"OK done")

def serve(port, state, prefix="xax.adapter."):
    server = socket.socket(socket.AF_UNIX)
    server.bind("\0" + prefix + port)
    server.listen()
    requests = []
    threading.Thread(target=driver, args=(server, state, requests), daemon=True).start()
    return requests

state = dict(read_only=False, global_rumble=True, pairing_seconds=0, restart_seconds=None,
             feedback=None, controllers=[])
requests = serve("1-2", state)
adapter = usb / "1-2"
adapter.mkdir()
for key, value in dict(idVendor="045e", idProduct="02e6", busnum="1", devnum="2").items():
    (adapter / key).write_text(value)
wait_for(lambda: ("Start pairing",) in layout())
click("Start pairing")
wait_for(lambda: requests == ["pair"])
state["pairing_seconds"] = 29
wait_for(lambda: ("Stop pairing  ·  29s left",) in layout())
# The light must keep flashing even when the driver snapshot is unchanged.
wait_for(lambda: led(icon()) == bytes.fromhex("ff092b23") and icon_changed.is_set())
icon_changed.clear()
wait_for(lambda: icon() == empty and icon_changed.is_set())
icon_changed.clear()
wait_for(lambda: led(icon()) == bytes.fromhex("ff092b23") and icon_changed.is_set())
click("Stop pairing  ·  29s left")
wait_for(lambda: requests[-1] == "pair --stop")
state.update(pairing_seconds=0, feedback={"state": "verifying"}, restart_seconds=17)
wait_for(lambda: ("Cancel pairing",) in layout())
restart = ("Restart this controller, hold sync again (17s)",)
resync = ("Hold sync again on the same controller (12s)",)
assert restart in layout()
state.update(restart_seconds=None, resync_seconds=12)
wait_for(lambda: resync in layout())
assert restart not in layout() and ("Cancel pairing",) in layout()
assert icon() == empty
icon_changed.clear()
click("Cancel pairing")
wait_for(lambda: requests.count("pair --stop") == 2)

# A first pairing needs a decision even though there is no ready pad yet.
approval = dict(slot=2, kind="device", request="0123456789abcdef", vendor=0x1234, product=0xabcd)
state.update(feedback={"state": "awaiting_approval"}, resync_seconds=None, approvals=[approval])
review = "Review pairing  ·  [2]"
wait_for(lambda: (review, "Approve device") in layout())
assert (review, "Uncertified device  ·  1234:abcd") in layout()
assert icon() == empty
click(review, "Deny")
wait_for(lambda: requests[-1] == "deny 0123456789abcdef")
approval["request"] = "fedcba9876543210"
wait_for(lambda: (review, "Request  ·  fedcba9876543210") in layout())
click(review, "Approve device")
wait_for(lambda: requests[-1] == "approve fedcba9876543210")

pad = dict(id=[2, 3, 4, 5, 6, 7], slot=2, name="Xbox Wireless Controller", nickname="Blue_Pad",
           layout="Gamepad", led=True, rumble=True, checking=False, signal_dbm=-56,
           firmware="5.20.7.0", profile=2, accessories=["Headset"],
           battery=dict(percent=50, charging=True, estimated=True, rechargeable=True, charge_error=False))
state.update(feedback=None, approvals=[], controllers=[pad])
label = "[2] Blue__Pad  ·  ~50% (charging)"
wait_for(lambda: icon() != empty and icon_changed.is_set())
wait_for(lambda: (label,) in layout())
assert resync not in layout()
one = icon()
assert all(one[size] != empty[size] for size in one)
portal.SettingChanged(appearance, "color-scheme", dbus.UInt32(2))
wait_for(lambda: shell() == bytes.fromhex("ff253349"))
assert icon() != empty_light
assert menu_icon(layout(), "Wi-Fi") == light_wifi
portal.SettingChanged(appearance, "color-scheme", dbus.UInt32(0))
wait_for(lambda: icon() == one)
assert menu_icon(layout(), "Wi-Fi") not in (light_wifi, dark_wifi)
assert len(registrations) == 1
for detail in ["Xbox Wireless Controller", "Signal  ·  ~-56 dBm", "Firmware  ·  5.20.7.0",
               "Profile  ·  2", "Accessory  ·  Headset"]:
    assert (label, "Details", detail) in layout()
assert (review,) not in layout()
# Old driver replies without the new optional fields remain usable.
assert (label, "Rename…") in layout() and ("Paired devices",) not in layout()
assert ("Diagnostics", "Driver 1-2  ·  unknown") in layout()
live = dict(id=pad["id"], nickname=pad["nickname"], name=pad["name"],
            state={"connected": 2}, rumble=True, chatpad=False)
saved = dict(live, id=[8]*6, nickname="Living_Room", state="offline", chatpad=None)
pending_pad = dict(saved, id=[6]*6, nickname=None, state="pending")
pad["rates"] = dict(wake_hz=125, input_hz=83)
state.update(paired=[live, saved, pending_pad], driver_version="0.0.1", channel=36)
offline = ("Paired devices", "Living__Room  ·  Offline  ·  0808")
wait_for(lambda: offline in layout())
assert (label, "Details", "Input 83 Hz  ·  Wake 125 Hz") in layout()
assert (label, "Details", "Channel  ·  36") in layout()
assert ("Diagnostics", "Driver 1-2  ·  0.0.1") in layout()
assert ("Diagnostics", "Version mismatch") in layout()
assert any(path[0] == "Diagnostics" and path[-1].startswith("Xax  ·  ") for path in layout())
assert ("Paired devices", "[2] Blue__Pad") in layout()
assert ("Paired devices", "Xbox Wireless Controller  ·  Pending  ·  0606") in layout()
assert offline + ("Chatpad",) not in layout() and offline + ("Identify",) not in layout()
assert icon() == one

# Only offer this setting when the driver advertises it. The connected
# and paired menus act on the same stable ID, even when slots change.
awake = "Awake during accessory use"
assert (label, awake) not in layout() and offline + (awake,) not in layout()
live["accessory_keep_awake"] = True
saved["accessory_keep_awake"] = False
wait_for(lambda: (label, awake) in layout() and offline + (awake,) in layout())
def check_toggle_order(*parent):
    rows = [path[-1] for path in layout() if path[:-1] == parent]
    assert rows[rows.index("Controller rumble") + 1] == awake, rows

check_toggle_order(label)
check_toggle_order(*offline)
assert layout()[label, awake][1]["toggle-state"] == 1
assert layout()[offline + (awake,)][1]["toggle-state"] == 0
click(label, awake)
wait_for(lambda: requests[-1] == "keep-awake 020304050607 off")
live["accessory_keep_awake"] = False
wait_for(lambda: layout()[label, awake][1]["toggle-state"] == 0)
assert layout()["Paired devices", "[2] Blue__Pad", awake][1]["toggle-state"] == 0
click(*offline, awake)
wait_for(lambda: requests[-1] == "keep-awake 080808080808 on")
saved["accessory_keep_awake"] = True
wait_for(lambda: layout()[offline + (awake,)][1]["toggle-state"] == 1)
assert layout()[label, awake][1]["toggle-state"] == 0

# The editor is unprivileged, passes user text literally and leaves polling active.
click(*offline, "Rename…")
wait_for(lambda: Path("dialog").exists() and not layout()[label, "Rename…"][1].get("enabled", True))
assert "--entry-text=Living_Room" in Path("dialog").read_text().splitlines()
pad["signal_dbm"] = -49
wait_for(lambda: (label, "Details", "Signal  ·  ~-49 dBm") in layout())
Path("name").write_text("José $(touch injected)\n")
wait_for(lambda: requests[-1] == "rename 080808080808 José $(touch injected)")
assert not Path("injected").exists()
wait_for(lambda: layout()[label, "Rename…"][1].get("enabled", True))
before = list(requests)
for answer in ["", "--clear\n"]:
    Path("name").unlink()
    Path("dialog").unlink()
    click(label, "Rename…")
    wait_for(lambda: Path("dialog").exists() and not layout()[label, "Rename…"][1].get("enabled", True))
    Path("name").write_text(answer)
    wait_for(lambda: layout()[label, "Rename…"][1].get("enabled", True))
    assert requests == before
assert ("Nicknames cannot start with a dash",) in layout()
# The terminal fallback handles Unicode input and the stable ID as well.
master, slave = pty.openpty()
with subprocess.Popen(["./xax", "tray", "--rename", "1-2", "020304050607"],
                      stdin=slave, stdout=slave, stderr=slave) as child:
    os.close(slave)
    try:
        os.write(master, "Café pad\n".encode())
        assert child.wait(timeout=4) == 0
        assert requests[-1] == "rename 020304050607 Café pad"
    finally:
        os.close(master)
        if child.poll() is None:
            child.kill()
click(label, "Clear nickname")
wait_for(lambda: requests[-1] == "rename 020304050607 --clear")
# Clearing the previous error changes the layout and invalidates the old row IDs.
wait_for(lambda: ("Nicknames cannot start with a dash",) not in layout())
click(*offline, "Controller rumble")
wait_for(lambda: requests[-1] == "rumble 080808080808 off")
click(*offline, "Unpair…", "Unpair Living__Room")
wait_for(lambda: requests[-1] == "unpair 080808080808")

# Keyboard approval is separate from device approval. Omit the ordinary
# switch until the time-limited prompt has been answered.
state["approvals"] = [dict(approval, kind="chatpad", request="0011223344556677")]
review = "Review Chatpad  ·  [2]"
wait_for(lambda: (review, "Allow keyboard input") in layout())
assert (label, "Chatpad") not in layout()
assert any("keyboard shortcuts" in path[-1] for path in layout() if path[0] == review)
click(review, "Allow keyboard input")
wait_for(lambda: requests[-1] == "approve 0011223344556677")
state["approvals"] = []
live["chatpad"] = True
keyboard = (label, "Chatpad", "Allow keyboard input")
wait_for(lambda: keyboard in layout() and layout()[keyboard][1]["toggle-state"] == 1)
click(*keyboard)
wait_for(lambda: requests[-1] == "chatpad 020304050607 off")
live["chatpad"] = False
wait_for(lambda: layout()[keyboard][1]["toggle-state"] == 0)
click(*keyboard)
wait_for(lambda: requests[-1] == "chatpad 020304050607 on")

# Use the correct accessory address and wait for the headset's readback.
audio = dict(slot=2, index=3, control_id="123.2.3", name="Stereo", mutes=None)
mixer = serve(audio["control_id"], {}, "xax.gip.")
state["headsets"] = [audio]
wait_for(lambda: (label, "Headset", "Waiting for headset volume…") in layout())
audio["mutes"] = dict(instance=9, microphone=False, speaker=True, writable=True, pending=False)
mic = (label, "Headset", "Mute microphone")
speaker = (label, "Headset", "Mute speakers")
wait_for(lambda: mic in layout())
rows = layout()
assert rows[mic][1]["toggle-state"] == 0 and rows[speaker][1]["toggle-state"] == 1
# The desktop gets separate artwork and native toggle metadata. Dynamic
# labels must retain the same symbol in the live and paired device menus.
assert menu_icon(rows, label) == menu_icon(rows, "Paired devices", "[2] Blue__Pad")
assert menu_icon(rows, "Global rumble") == menu_icon(rows, label, "Controller rumble")
assert menu_icon(rows, label, "Headset") == menu_icon(rows, label, "Details", "Accessory  ·  Headset")
paths = [
    ("Xax  ·  1 controller connected",), ("USB  ·  1-2",), ("Start pairing",), (label,),
    ("Paired devices",), ("Global rumble",), ("Wi-Fi",), ("Diagnostics",), ("Hide tray icon",),
    (label, "Identify"), (label, "Test rumble"), (label, "Headset"), (label, "Details"),
    (label, "Rename…"), (label, "Clear nickname"), (label, "Turn off controller"),
    (label, "Unpair…"), mic, speaker, ("Diagnostics", "Live status…"),
    ("Diagnostics", "Save read-only report…"),
]
assert len({menu_icon(rows, *path) for path in paths}) == len(paths)
assert "icon-data" not in rows["Wi-Fi", "Dedicated"][1]
click(*mic)
wait_for(lambda: mixer == ["mixer microphone-mute 1 9"])
audio["mutes"]["pending"] = True
wait_for(lambda: not layout()[speaker][1].get("enabled", True))
audio["mutes"].update(pending=False, microphone=True)
wait_for(lambda: layout()[mic][1]["toggle-state"] == 1)
click(*speaker)
wait_for(lambda: mixer[-1] == "mixer speaker-mute 0 9")
audio["mutes"].update(speaker=False)
wait_for(lambda: layout()[speaker][1]["toggle-state"] == 0)
click(*speaker)
wait_for(lambda: mixer[-1] == "mixer speaker-mute 1 9")
audio["mutes"].update(speaker=True)
wait_for(lambda: layout()[speaker][1]["toggle-state"] == 1)
click(*mic)
wait_for(lambda: mixer[-1] == "mixer microphone-mute 0 9")
audio["mutes"].update(writable=False, microphone=False)
wait_for(lambda: (label, "Headset", "Read-only controls") in layout())
assert not layout()[mic][1].get("enabled", True)
standalone = dict(saved, id=[9]*6, nickname=None, name="Stereo", state={"connected": 3})
state.update(controllers=[], headsets=[dict(audio, slot=3, index=0, control_id="123.3.0")],
             paired=[live, saved, pending_pad, standalone])
wait_for(lambda: ("[3] Stereo", "Mute speakers") in layout())
headset_rows = layout()
assert menu_icon(headset_rows, "[3] Stereo") == menu_icon(headset_rows, "Paired devices", "[3] Stereo")
assert menu_icon(headset_rows, "[3] Stereo") == menu_icon(rows, label, "Headset")
assert icon() == empty and offline in layout()

# Long Unicode and escaped names must not push the charge or state off the row.
long_pad = dict(pad, nickname="é_" * 21, name="Model " * 30, accessories=["Headset\n" * 40])
state.update(controllers=[long_pad], headsets=[], paired=[dict(saved, nickname="Z"*64)])
wait_for(lambda: any(path[0].endswith("…  ·  ~50% (charging)") for path in layout()))
assert any(path[-1].endswith("…  ·  Offline  ·  0808") for path in layout())
state.update(controllers=[pad], paired=[live, saved])
wait_for(lambda: (label,) in layout())
for action, cmd in [("Identify", "identify"), ("Test rumble", "test-rumble"),
                    ("Turn off controller", "power-off")]:
    click(label, action)
    wait_for(lambda: requests[-1] == cmd + " 020304050607")
pad["checking"] = True
busy = label + "  ·  Checking…"
wait_for(lambda: (busy,) in layout())
for action in ["Identify", "Test rumble", "Turn off controller"]:
    assert not layout()[busy, action][1].get("enabled", True)

# The device switch reflects the saved preference, even under global mute.
pad["checking"] = False
red = dict(pad, slot=1, id=[4]*6, nickname="Red", battery=None, led=False)
state["controllers"] = [red, pad]
wait_for(lambda: ("[1] Red",) in layout())
click(label, "Controller rumble")
wait_for(lambda: requests[-1] == "rumble 020304050607 off")
pad["rumble"] = False
muted = label + "  ·  Rumble off"
wait_for(lambda: (muted,) in layout())
assert layout()[muted, "Controller rumble"][1]["toggle-state"] == 0
assert not layout()[muted, "Test rumble"][1].get("enabled", True)
assert layout()["[1] Red", "Controller rumble"][1]["toggle-state"] == 1
assert layout()["[1] Red", "Test rumble"][1].get("enabled", True)
click("Global rumble")
wait_for(lambda: requests[-1] == "rumble off")
state["global_rumble"] = False
wait_for(lambda: (muted, "Global rumble is off") in layout())
check_toggle_order(muted)
assert not layout()["[1] Red", "Identify"][1].get("enabled", True)
click(muted, "Controller rumble")
wait_for(lambda: requests[-1] == "rumble 020304050607 on")
pad["rumble"] = True
wait_for(lambda: (label,) in layout())
assert not layout()[label, "Test rumble"][1].get("enabled", True)
assert layout()[label, "Identify"][1].get("enabled", True)
assert layout()[label, "Controller rumble"][1]["toggle-state"] == 1
click("Global rumble")
wait_for(lambda: requests[-1] == "rumble on")
state.update(global_rumble=True, controllers=[pad])
wait_for(lambda: layout()[label, "Test rumble"][1].get("enabled", True))
assert (label, "Global rumble is off") not in layout()
assert (label, "Unpair Blue__Pad") not in layout()
click(label, "Unpair…", "Unpair Blue__Pad")
wait_for(lambda: requests[-1] == "unpair 020304050607")

# Limit checks and power commands to the capabilities of the primary device.
light = dict(pad, slot=1, id=[6]*6, nickname="Light", rumble=None, battery=None,
             firmware=None, signal_dbm=None, profile=None, accessories=[])
wheel = dict(light, slot=3, id=[10]*6, nickname="Wheel", layout="Wheel", rumble=True)
state["controllers"] = [light, wheel]
wait_for(lambda: ("[3] Wheel",) in layout())
items = layout()
assert ("[1] Light", "Identify") in items
assert ("[1] Light", "Controller rumble") not in items
assert ("[1] Light", "Test rumble") not in items
assert ("[3] Wheel", "Controller rumble") in items
for action in ["Identify", "Test rumble", "Turn off controller"]:
    assert ("[3] Wheel", action) not in items
state["controllers"] = [pad]

# Reusing the same slot on another radio must route to its own port and ID.
second = dict(state, controllers=[dict(pad, nickname="Other", id=[8]*6, battery=None)],
              paired=[dict(live, nickname="Other", id=[8]*6), pending_pad])
shutil.copytree(adapter, usb / "1-3")
wait_for(lambda: ("USB  ·  1-3  ·  Driver offline",) in layout())
other = serve("1-3", second)
wait_for(lambda: ("Xax  ·  2 controllers connected",) in layout())
click("[2] Other", "Identify")
wait_for(lambda: other == ["identify 080808080808"])
click("[2] Other", "Turn off controller")
wait_for(lambda: other[-1] == "power-off 080808080808")
assert requests[-1] == "unpair 020304050607"
(usb / "1-3").rename("/sys/unplugged2")
state.update(controllers=[dict(pad, slot=i, id=[i]*6) for i in range(1, 17)],
             paired=[dict(live, state={"connected": i}, id=[i]*6) for i in range(1, 17)])
wait_for(lambda: ("Xax  ·  16 controllers connected",) in layout())
assert ("Connected devices",) in layout()
assert ("Paired devices", "Devices 13–16", "[16] Blue__Pad") in layout()
assert len([p for p in layout() if len(p) == 1]) < 15
full = icon()
assert all(full[size] not in (one[size], empty[size]) for size in full)
icon_changed.clear()
adapter.rename("/sys/unplugged")
wait_for(lambda: icon() == empty and icon_changed.is_set())
# The Wi-Fi submenu works without any active radio or control socket.
def setting(label, checked):
    row = layout().get(("Wi-Fi", label))
    return row and row[1].get("enabled", True) and row[1]["toggle-state"] == checked

assert setting("Enable Wi-Fi mode", 0)
assert ("Wi-Fi", "Run diagnostics…") not in layout()
assert ("Diagnostics", "Live status…") in layout()

def launch(label, args):
    Path("terminal").unlink(missing_ok=True)
    Path("close-terminal").unlink(missing_ok=True)
    click("Diagnostics", label)
    wait_for(lambda: Path("terminal").exists() and Path("terminal").read_text().splitlines() ==
             ["--", "/tmp/xax", *args])
    assert not Path("authorized").exists()
    wait_for(lambda: not layout()["Diagnostics", label][1].get("enabled", True))
    assert setting("Enable Wi-Fi mode", 0)

def close_terminal(label):
    Path("close-terminal").touch()
    wait_for(lambda: layout()["Diagnostics", label][1].get("enabled", True))

launch("Live status…", ["status", "--watch"])
assert layout()["Diagnostics", "Run diagnostics…"][1].get("enabled", True)
close_terminal("Live status…")

# Run each captured command in a real pseudo-terminal. The report-only
# path must never offer active tests, including with an interactive input.
for report_only in [False, True]:
    label = "Save read-only report…" if report_only else "Run diagnostics…"
    launch(label, ["wifi", "diagnose", "--from-tray"] + (["--report-only"] if report_only else []))
    home = Path("/tmp/test home") / str(report_only)
    home.mkdir(parents=True)
    master, slave = pty.openpty()
    with subprocess.Popen(Path("terminal").read_text().splitlines()[1:],
                          env=dict(os.environ, HOME=str(home)), cwd="/",
                          stdin=slave, stdout=slave, stderr=slave) as child:
        os.close(slave)
        try:
            output = b""
            def read_until(marker):
                global output
                while marker not in output:
                    assert select.select([master], [], [], 4)[0], output
                    output += os.read(master, 4096)
            if not report_only:
                read_until(b"Continue to active test options?")
                os.write(master, b"\n")
            read_until(b"Press Enter to close this window.")
            if report_only:
                assert b"Continue to active test options?" not in output and b"sudo" not in output
            assert child.poll() is None
            log, = home.glob("xax-diagnostic-*.jsonl")
            assert str(log).encode() in output and log.stat().st_mode & 0o777 == 0o600
            assert json.loads(log.read_text().splitlines()[-1])["data"]["event"] == "finished"
            os.write(master, b"\n")
            child.wait(timeout=4)
        finally:
            os.close(master)
            if child.poll() is None:
                child.kill()
    assert not Path("authorized").exists()
    close_terminal(label)
assert setting("Shared", 1) and setting("Dedicated", 0)
assert layout()["Wi-Fi", "Dedicated"][1]["toggle-type"] == "radio"
Path("cancel").touch()
click("Wi-Fi", "Dedicated")
wait_for(lambda: ("Wi-Fi change cancelled",) in layout())
assert setting("Shared", 1)
Path("cancel").unlink()
click("Wi-Fi", "Dedicated")
wait_for(lambda: setting("Dedicated", 1))
assert setting("Enable Wi-Fi mode", 0)
click("Wi-Fi", "Enable Wi-Fi mode")
wait_for(lambda: setting("Enable Wi-Fi mode", 1))
assert (wants / "xax-wifi@wl0.service").is_symlink()
click("Wi-Fi", "Shared")
wait_for(lambda: setting("Shared", 1))
assert ("Wi-Fi", "On Ethernet, play can pause Wi-Fi auto-connect") in layout()
assert ("Wi-Fi", "Sharing a connection may interrupt Wi-Fi") in layout()
assert ("Wi-Fi", "Waiting for a Wi-Fi connection") not in layout()
click("Wi-Fi", "Enable Wi-Fi mode")
wait_for(lambda: setting("Enable Wi-Fi mode", 0))
assert not list(wants.iterdir())
shutil.copytree(station, station.parent / "wl1")
interface("wl1", 1, 13)
wait_for(lambda: ("Wi-Fi", "Enable Wi-Fi mode on…", "wl0") in layout())
click("Wi-Fi", "Enable Wi-Fi mode on…", "wl0")
wait_for(lambda: setting("Enable Wi-Fi mode", 1))
assert Path("authorized").read_text().splitlines() == [
    "/usr/local/bin/xax wifi " + request for request in
    ["mode dedicated", "mode dedicated", "on wl0", "mode shared", "off", "on wl0"]
]
(station / "carrier").write_text("1")
(station.parent / "wl1/carrier").write_text("1")
# The enabled Wi-Fi card takes over without restarting the tray.
card = serve("wifi:wl0", dict(second, read_only=True))
wait_for(lambda: ("Read-only session",) in layout())
assert ("Start pairing",) not in layout() and ("[2] Other", "Unpair…") not in layout()
assert not layout()["[2] Other", "Controller rumble"][1].get("enabled", True)
assert not layout()["[2] Other", awake][1].get("enabled", True)
assert ("[2] Other", "Rename…") not in layout()
assert ("Paired devices", "[2] Other", "Unpair…") not in layout()
assert ("[2] Other", "Chatpad", "For this connection only") in layout()
click("[2] Other", "Identify")
wait_for(lambda: card == ["identify 080808080808"])
(wants / "xax-wifi@wl0.service").rename(wants / "xax-wifi@wl1.service")
wait_for(lambda: ("Wi-Fi  ·  wl1  ·  Driver offline",) in layout())
assert icon() == empty

# The watcher owns the status even if a local link sample has changed.
block = station.parent / "wl1/phy80211/rfkill0"
block.mkdir()
(block / "soft").write_text("1")
pending = dict(state="failed", reason="Channel unavailable", retry="channel_change")
def watcher_status(server):
    while True:
        peer, _ = server.accept()
        with peer:
            peer.sendall(json.dumps(dict(wifi_service=pending, pairing=False,
                                         pairing_seconds=0, connected=0, devices=[])).encode())
server = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
server.bind("\0xax.status.wifi:wl1")
server.listen()
threading.Thread(target=watcher_status, args=(server,), daemon=True).start()
wait_for(lambda: any(path[0].startswith("Wi-Fi  ·  wl1  ·  Channel unavailable") for path in layout() if path))
assert ("Start pairing",) not in layout()
assert icon() == empty
view = json.loads(subprocess.check_output(["/tmp/build", "status", "--json"]))["adapters"][0]
assert view["wifi_service"] == pending and not view["online"] and "devices" not in view
assert b"Channel unavailable" in subprocess.check_output(["/tmp/build", "probe"])
assert b"Waiting for a compatible channel" in subprocess.check_output(["/tmp/build", "wifi", "status"])
# A long driver reason must not set the width of the entire tray menu.
pending.update(reason="channel 149 unavailable for initiating Xbox Wireless on this radio",
               retry="link_change")
retry = "Will retry when the Wi-Fi link changes"
wait_for(lambda: (retry,) in layout())
rows = [path[0] for path, (_, props) in layout().items()
        if len(path) == 1 and not props.get("enabled", True)]
assert all(len(row) <= 48 for row in rows), rows
assert "Wi-Fi  ·  wl1" in rows and pending["reason"] + " " + retry in " ".join(rows), rows
assert "off and on" not in " ".join(rows)
assert setting("Enable Wi-Fi mode", 1)
pending.update(reason="é" * 240, retry="next_check")
wait_for(lambda: ("Retrying automatically",) in layout())
rows = [path[0] for path in layout() if len(path) == 1 and path[0].startswith("é")]
assert len(rows) <= 3 and rows[-1] == "é" * 47 + "…", rows
click("Hide tray icon")
assert process.wait(timeout=4) == 0
assert "hidden" in tray("status")
assert not tray()
assert len(registrations) == 1
assert "enabled" in tray("show")
wait_for(lambda: len(registrations) == 2)
assert "hidden" in tray("hide")
wait_for(lambda: not bus.name_has_owner(registrations[-1]))
assert "enabled" in tray("show")
wait_for(lambda: len(registrations) == 3)
Path("xax").unlink()
wait_for(lambda: not bus.name_has_owner(registrations[-1]))
print("Tray lifecycle passed.")
PY
