#!/usr/bin/env bash
# Exercise the desktop protocol and real CLI with a private bus, USB tree and
# abstract socket namespace. No running Xax service or desktop is involved.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
cargo build --locked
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
    --tmpfs /etc/systemd/system --ro-bind "$PWD/target/debug/xax" /tmp/build \
    --unsetenv XDG_RUNTIME_DIR --setenv HOME /tmp --setenv XDG_CONFIG_HOME /tmp/config --chdir /tmp \
    -- dbus-run-session -- /usr/bin/python3 - <<'PY'
import dbus, dbus.service, dbus.mainloop.glib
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
  enable) ln -s ../xax-wifi@.service "$3" ;;
  disable) unlink "$3" ;;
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
os.environ["PATH"] = "/usr/local/bin:/usr/bin"
station = Path("/sys/class/net/wl0")
(station / "phy80211/device").mkdir(parents=True)
(station / "type").write_text("1")
(station / "carrier").write_text("0")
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
            path += (str(props.get("label", "")),)
            yield path, (i, props)
        for child in children:
            yield from walk(child, path)
    return dict(walk(menu.GetLayout(0, -1, [])[1], ()))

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
# Panels rely on NewIcon even when they read the pixmap during an update.
icon_changed = threading.Event()
item.connect_to_signal("NewIcon", icon_changed.set, dbus_interface=sni)
portal.SettingChanged(appearance, "color-scheme", dbus.UInt32(1))
wait_for(lambda: shell() == bytes.fromhex("fff0f6ff") and icon_changed.is_set())
empty = icon()
assert led(empty) == bytes.fromhex("ff53f594")
assert all(empty[size] != empty_light[size] for size in empty)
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

def serve(port, state):
    server = socket.socket(socket.AF_UNIX)
    server.bind("\0xax.adapter." + port)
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
restart = ("Restart the same controller and hold sync again (17s)",)
resync = ("Hold sync again on the same controller (12s)",)
assert restart in layout()
state.update(restart_seconds=None, resync_seconds=12)
wait_for(lambda: resync in layout())
assert restart not in layout() and ("Cancel pairing",) in layout()
assert icon() == empty
icon_changed.clear()
click("Cancel pairing")
wait_for(lambda: requests.count("pair --stop") == 2)

pad = dict(id=[2, 3, 4, 5, 6, 7], slot=2, name="Xbox Wireless Controller", nickname="Blue_Pad",
           layout="Gamepad", led=True, rumble=True, checking=False, signal_dbm=-56,
           firmware="5.20.7.0", profile=2, accessories=["Headset"],
           battery=dict(percent=50, charging=True, estimated=True, rechargeable=True, charge_error=False))
state.update(feedback=None, resync_seconds=None, controllers=[pad])
label = "[2] Blue__Pad  ·  ~50% (charging)"
wait_for(lambda: icon() != empty and icon_changed.is_set())
wait_for(lambda: (label,) in layout())
assert resync not in layout()
one = icon()
assert all(one[size] != empty[size] for size in one)
portal.SettingChanged(appearance, "color-scheme", dbus.UInt32(2))
wait_for(lambda: shell() == bytes.fromhex("ff253349"))
assert icon() != empty_light
portal.SettingChanged(appearance, "color-scheme", dbus.UInt32(0))
wait_for(lambda: icon() == one)
assert len(registrations) == 1
for detail in ["Xbox Wireless Controller", "Signal  ·  ~-56 dBm", "Firmware  ·  5.20.7.0",
               "Profile  ·  2", "Accessory  ·  Headset"]:
    assert (label, "Details", detail) in layout()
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
second = dict(state, controllers=[dict(pad, nickname="Other", id=[8]*6, battery=None)])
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
state["controllers"] = [dict(pad, slot=i, id=[i]*6) for i in range(1, 17)]
wait_for(lambda: ("Xax  ·  16 controllers connected",) in layout())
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
click("Wi-Fi", "Run diagnostics…")
wait_for(lambda: Path("terminal").exists() and Path("terminal").read_text().splitlines() ==
         ["--", "/tmp/xax", "wifi", "diagnose", "--from-tray"])
assert not Path("authorized").exists()
wait_for(lambda: not layout()["Wi-Fi", "Run diagnostics…"][1].get("enabled", True))
assert setting("Enable Wi-Fi mode", 0)
# Run the captured command in a real pseudo-terminal with the fixture
# card. Decline sudo and check that the location survives a setup error.
home = Path("/tmp/test home")
home.mkdir()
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
        read_until(b"Continue to active test options?")
        os.write(master, b"\n")
        read_until(b"Press Enter to close this window.")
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
Path("close-terminal").touch()
wait_for(lambda: layout()["Wi-Fi", "Run diagnostics…"][1].get("enabled", True))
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
assert ("Wi-Fi", "Works offline and keeps auto-connect enabled") in layout()
assert ("Wi-Fi", "Waiting for a Wi-Fi connection") not in layout()
click("Wi-Fi", "Enable Wi-Fi mode")
wait_for(lambda: setting("Enable Wi-Fi mode", 0))
assert not list(wants.iterdir())
shutil.copytree(station, station.parent / "wl1")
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
