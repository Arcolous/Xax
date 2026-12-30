#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Exercise the built CLI with fake hardware and real systemd enablement links.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
# Keep the private GET_INTERFACE fixture out of normal CLI builds.
cargo rustc --locked --config 'profile.simulated.inherits="dev"' --profile simulated --bin xax -- --cfg xax_simulated_station
runner=$(cargo test --locked --bin xax --no-run --message-format=json-render-diagnostics | python3 -c '
import json, sys
runner, = (m["executable"] for m in map(json.loads, sys.stdin)
           if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "xax")
print(runner)')
bwrap --unshare-user --uid 0 --gid 0 --unshare-net --unshare-pid --die-with-parent \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp --tmpfs /sys \
    --tmpfs /etc --tmpfs /usr/local --tmpfs /var/lib --ro-bind "$PWD" /tmp/src \
    --ro-bind /usr/bin /tmp/tools --tmpfs /usr/bin --ro-bind "$runner" /tmp/scan-test \
    --chdir /tmp -- /tmp/tools/bash -euo pipefail <<'TEST'
# Xax invokes nmcli by absolute path. Supply it even on hosts without NetworkManager.
export PATH=/tmp/bin:/usr/bin:/tmp/tools
ln -s /tmp/tools/{bash,systemctl} /usr/bin/
mkdir -p bin /var/lib/xax /sys/bus/usb/devices /sys/class/net /etc/systemd/system
install -m0644 src/packaging/{xax-wifi@.service,xax-gamepads.service} /etc/systemd/system/
touch /etc/systemd/system/multi-user.target
ln -s /tmp/src/target/simulated/xax bin/xax
# Exercise the root-only diagnostic projection with the test adapter.
./scan-test --ignored --exact radio::synthetic_slim::linux_status_follows_a_running_adapter_session
# A computer-card session has no USB device. Keep the sleep hook waiting
# until the last station cleanup releases its shared lock.
mkdir -m 0700 /run/xax-sleep /var/lib/xax-bonds
exec {session}</var/lib/xax-bonds
flock --shared "$session"
xax prepare-sleep {session}<&- &
hook=$!
sleep 0.25
kill -0 "$hook"
exec {session}<&-
wait "$hook"
rmdir /var/lib/xax-bonds /run/xax-sleep
cat > bin/systemctl <<'EOF'
#!/bin/bash
set -eu
echo "$*" >> /tmp/log
case $1 in
    is-active) echo "${service_state:-active}" ;;
    try-restart)
        [[ $# == 2 && $2 == xax-wifi@*.service && -z ${fail_switch:-} ]] ;;
    show) [[ $2 == -p && $3 == ExecMainStatus && $4 == --value ]]; echo 69 ;;
    enable|disable)
        [[ $2 == --now && $3 == xax-wifi@*.service ]]
        exec /usr/bin/systemctl --root=/ "$1" "${@:3}" ;;
    *) exit 99 ;;
esac
EOF
chmod +x bin/systemctl
cat > /usr/bin/nmcli <<'EOF'
#!/bin/bash
if [[ ${XAX_TEST_OBSERVER:-} = yes ]]; then
    active=/org/freedesktop/NetworkManager/ActiveConnection
    carrier=/sys/class/net/wl-card/carrier
    case "$*" in
        "--wait 4 --colors no -g connection.uuid connection show apath $active/8")
            echo 11111111-2222-3333-4444-555555555555; exit ;;
        "--wait 4 --colors no -g connection.uuid connection show apath $active/9")
            echo 11111111-2222-3333-4444-666666666666; exit ;;
        '--wait 10 --colors no device disconnect wl-card')
            echo 0 > "$carrier"; echo 30 > /tmp/nm-state; echo / > /tmp/activation
            echo disconnect >> /tmp/observer-actions
            [[ ! -e /tmp/disconnect-timeout ]]; exit ;;
        '--wait 4 --colors no device set wl-card managed no')
            echo 10 > /tmp/nm-state; echo pause >> /tmp/observer-actions; exit ;;
        '--wait 4 --colors no device set wl-card managed reset')
            echo 30 > /tmp/nm-state; echo reset >> /tmp/observer-actions; exit ;;
        '--wait 30 --colors no connection up uuid 11111111-2222-3333-4444-555555555555 ifname wl-card')
            [[ $(< /tmp/nm-state) = 30 && $(< /tmp/activation) = / ]] || exit 99
            echo 1 > "$carrier"; echo 100 > /tmp/nm-state; echo "$active/8" > /tmp/activation
            echo rejoin >> /tmp/observer-actions; exit ;;
    esac
fi
case "$*" in
    '--wait 4 --colors no -g GENERAL.STATE device show wl-card') cat /tmp/nm-state ;;
    '--wait 4 --colors no -g STARTUP general status') cat /tmp/startup ;;
    '--wait 4 --colors no -g VERSION general status') echo 1.58.1 ;;
    '--wait 4 --colors no --version') echo 'nmcli tool, version 1.58.1' ;;
    '--wait 4 --colors no -g 802-11-wireless.bssid,802-11-wireless.band,802-11-wireless.channel connection show apath /org/freedesktop/NetworkManager/ActiveConnection/8')
        [[ -f /tmp/roam-aps ]] || exit 99
        if [[ -f /tmp/locked ]]; then cat /tmp/locked; else printf '\n\n0\n'; fi ;;
    '--wait 4 --colors no -t -e no -f IN-USE,FREQ,SIGNAL,SSID-HEX,SECURITY,BSSID device wifi list ifname wl-card --rescan no')
        cat /tmp/roam-aps ;;
    '--wait 4 --colors no -t -e no -f IN-USE,FREQ,SIGNAL,SSID-HEX,SECURITY,BSSID device wifi list ifname wl-card --rescan yes')
        echo requested >> /tmp/scans
        cat /tmp/refreshed > /tmp/roam-aps && cat /tmp/roam-aps ;;
    '--wait 4 --colors no -g GENERAL.CON-PATH device show wl-card')
        if [[ -e /tmp/fail-once ]]; then
            unlink /tmp/fail-once
            if [[ -e /tmp/replace ]]; then echo "/org/freedesktop/NetworkManager/ActiveConnection/99" > /tmp/activation; fi
            exit 1
        fi
        [[ -z ${nm_error:-} ]] || exit "$nm_error"
        cat /tmp/activation ;;
    '--wait 4 --colors no device set wl-card managed reset') echo reset >> /tmp/nm-changes ;;
    *) echo "unexpected $*" >> /tmp/nm-changes; exit 99 ;;
esac
EOF
chmod +x /usr/bin/nmcli
test "$(xax wifi mode)" = shared
xax wifi mode dedicated
test "$(xax wifi mode)" = dedicated
xax wifi mode shared
xax wifi > overview
xax wifi status > status
grep -q 'is off' status
[[ $(wc -l < status) == 1 ]]
grep -Fxf status overview
grep -q 'sudo xax wifi on' overview
grep -q 'sudo xax wifi off' overview
grep -q '30 seconds' overview
grep -q '60 seconds' overview
grep -q 'xax wifi --help' overview
test ! -e log
usb=/sys/bus/usb/devices/1-2
mkdir -p "$usb/1-2:1.0"
echo 045e > "$usb/idVendor"
echo 02e6 > "$usb/idProduct"
echo 1 > "$usb/busnum"
echo 7 > "$usb/devnum"
station() {
    local path=/sys/class/net/$1
    mkdir -p "$path/phy80211" "$2"
    ln -s "$2" "$path/phy80211/device"
    echo 02:11:22:33:44:55 > "$path/phy80211/macaddress"
    echo 1 > "$path/type"
    echo 1 > "$path/carrier"
    python3 src/tests/wifi_station.py "$1" "${3:-5}" "${4:-23}" "${5:-2}"
}
station wlan0 "$usb/1-2:1.0" 2 15
# A receiver without a station must still produce useful evidence. No
# privileged actions, fallback to a card or capture in a noninteractive run.
for model in 02e6 02fe 02f9 091e; do
    echo "$model" > "$usb/idProduct"
    xax wifi diagnose --port 1-2 --capture --output "$model.jsonl" </dev/null
    grep -q '"driver":"unbound"' "$model.jsonl"
    if grep -E '1-2|wlan0|/sys/|/dev/' "$model.jsonl"; then exit 1; fi
    test ! -e "$model.jsonl.pcap"
    test ! -e "$model.jsonl.pcapng"
    xax wifi replay "$model.jsonl" | grep -F "045e:$model"
done
echo 02e6 > "$usb/idProduct"
ln -s /drivers/mt76x2u "$usb/1-2:1.0/driver"
mkdir -p "$usb/1-2:1.0/net" /sys/class/net/wlan0/phy80211/rfkill4
ln -s /sys/class/net/wlan0 "$usb/1-2:1.0/net/wlan0"
echo 15 > /sys/class/net/wlan0/ifindex
echo 2 > /sys/class/net/wlan0/phy80211/index
echo 0 > /sys/class/net/wlan0/phy80211/rfkill4/hard
echo 1 > /sys/class/net/wlan0/phy80211/rfkill4/soft
xax wifi diagnose --report-only --output blocked.jsonl
grep -q '"blocked":true' blocked.jsonl
xax wifi diagnose wlan0 --report-only --output blocked-by-name.jsonl
grep -q '"blocked":true' blocked-by-name.jsonl
test "$(< /sys/class/net/wlan0/phy80211/rfkill4/soft)" = 1
unlink "$usb/1-2:1.0/driver"
unlink "$usb/1-2:1.0/net/wlan0"
if xax wifi on || xax wifi on wlan0; then exit 1; fi
test ! -e log
station wl-card /sys/devices/pci
# One radio, with temporary monitor/AP, guest AP and a later virtual station.
station guest-ap /sys/devices/pci 5 26 3
station xax5ap /sys/devices/pci 5 27 3
station xax5rx /sys/devices/pci 5 28 6
station alias0 /sys/devices/pci 5 29
for invalid in guest-ap xax5ap xax5rx; do
    if xax wifi on "$invalid"; then exit 1; fi
done
test ! -e log
xax wifi on 2>warning | grep 'standby, Xbox receiver preferred'
device_link='/etc/systemd/system/sys-subsystem-net-devices-wl\x2dcard.device.wants/xax-wifi@wl\x2dcard.service'
test -L "$device_link"
if grep -F 'non-existent unit' warning; then exit 1; fi
for extra in guest-ap xax5ap xax5rx alias0; do
    mv "/sys/class/net/$extra" /tmp/
done
test "$(< /var/lib/xax/wifi-radio)" = 'wl-card 02:11:22:33:44:55'
# Disappearance leaves enablement intact. Reusing the name with a different
# physical radio cannot start an automatic session or replace the selection.
mv /sys/class/net/wl-card /tmp/replug
test -L "$device_link"
mkdir /sys/class/net/wl-card
RUNTIME_DIRECTORY=/run/xax-wifi-wl-card xax wifi run wl-card --auto 2>&1 | grep 'No matching Wi-Fi selection'
station wl-card /sys/devices/other
echo 02:11:22:33:44:66 > /sys/class/net/wl-card/phy80211/macaddress
RUNTIME_DIRECTORY=/run/xax-wifi-wl-card xax wifi run wl-card --auto 2>&1 | grep 'No matching Wi-Fi selection'
if xax wifi on wl-card; then exit 1; fi
test "$(< /var/lib/xax/wifi-radio)" = 'wl-card 02:11:22:33:44:55'
mv /sys/class/net/wl-card /tmp/other
mv /tmp/replug /sys/class/net/wl-card
# The original hardware can have a new ifindex after replug.
python3 src/tests/wifi_station.py wl-card 5 31
grep -q 'Warning.*wl-card' warning
grep -q 'xax pair --wait' warning
grep -q '6 GHz to 5 GHz' warning
grep -q 'prefers 5 GHz on the same network' warning
grep -q '30 seconds' warning
grep -q '60 seconds' warning
xax wifi > overview
grep 'on for wl-card' overview
grep -q 'sudo xax wifi off' overview
mkdir -p /run/xax-wifi-wl-card
touch /run/xax-wifi-wl-card/stalled
xax wifi on 2>/dev/null | grep 'on for wl-card'
test ! -e /run/xax-wifi-wl-card/stalled
rmdir /run/xax-wifi-wl-card
station wlan1 /sys/devices/pci2 6 24
if xax wifi on wlan1; then exit 1; fi
xax wifi off
test ! -L "$device_link"
test ! -e /var/lib/xax/wifi-radio
xax wifi status | grep 'is off'
if xax wifi on; then exit 1; fi
# Quiet enablement must still surface an actual device-link conflict.
mkdir -p "${device_link%/*}"
touch "$device_link"
if xax wifi on wl-card 2>conflict; then cat conflict >&2; exit 1; fi
grep -Fq 'could not enable' conflict
test -f "$device_link"
test ! -L "$device_link"
test ! -e /var/lib/xax/wifi-radio
boot_link="/etc/systemd/system/multi-user.target.wants/${device_link##*/}"
test ! -L "$boot_link"
unlink "$device_link"
# Reproduce a successful systemctl exit with only the boot link on any
# systemd version, then verify a retry repairs the missing device link.
template=/etc/systemd/system/xax-wifi@.service
sed -i 's/^WantedBy=.*/WantedBy=multi-user.target/' "$template"
if xax wifi on wl-card 2>partial; then cat partial >&2; exit 1; fi
grep -Fq "$device_link" partial
test -L "$boot_link"
test ! -L "$device_link"
install -m0644 src/packaging/xax-wifi@.service "$template"
xax wifi on wl-card 2>/dev/null | grep 'on for wl-card'
test -L "$device_link"
test "$(cat /sys/class/net/wl-card/carrier)" = 1
# Removing the dongle makes the enabled service the default for commands.
# No real sockets are needed to test discovery and the offline status.
mv "$usb" /tmp/receiver
xax probe | grep -F 'wifi:wl-card'
xax status --json | grep -F '"port":"wifi:wl-card"'
xax wifi status | grep -F 'Wi-Fi connected'
echo 0 > /sys/class/net/wl-card/carrier
python3 src/tests/wifi_station.py wl-card 5 23
xax wifi status | grep -F 'Wi-Fi disconnected, independent session not ready'
# Use a private system bus. The fake station begins activation with carrier
# still down, before the radio can accept a managed connection.
mkdir -p /run/NetworkManager/devices
echo 'root:x:0:0:root:/tmp:/bin/bash' > /etc/passwd
echo starting > startup
env -u XDG_RUNTIME_DIR dbus-run-session --dbus-daemon=/tmp/tools/dbus-daemon -- /tmp/tools/python3 - <<'PY'
import dbus, dbus.service, dbus.mainloop.glib
import os, subprocess
from pathlib import Path
from gi.repository import GLib

dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
nm = "org.freedesktop.NetworkManager"
root = "/org/freedesktop/NetworkManager"
device = root + "/Devices/23"
owner = dbus.service.BusName(nm, bus)

class Manager(dbus.service.Object):
    @dbus.service.method(dbus.PROPERTIES_IFACE, "s", "a{sv}")
    def GetAll(self, interface):
        assert interface == nm
        return {"Startup": dbus.Boolean(Path("startup").read_text().strip() != "started")}

    @dbus.service.method(dbus.PROPERTIES_IFACE, "ss", "v")
    def Get(self, interface, name):
        return self.GetAll(interface)[name]

    @dbus.service.method(nm, "s", "o")
    def GetDeviceByIpIface(self, name):
        assert name == "wl-card"
        return device

ap_path = root + "/AccessPoint/4"
class AccessPoint(dbus.service.Object):
    @dbus.service.method(dbus.PROPERTIES_IFACE, "s", "a{sv}")
    def GetAll(self, interface):
        assert interface == nm + ".AccessPoint"
        return {"Frequency": dbus.UInt32(Path("frequency").read_text().strip())}

    @dbus.service.method(dbus.PROPERTIES_IFACE, "ss", "v")
    def Get(self, interface, name):
        return self.GetAll(interface)[name]

class Station(dbus.service.Object):
    @dbus.service.method(dbus.PROPERTIES_IFACE, "s", "a{sv}")
    def GetAll(self, interface):
        if interface == nm + ".Device.Wireless":
            known = Path("frequency").read_text().strip() != "-"
            return {"ActiveAccessPoint": dbus.ObjectPath(ap_path if known else "/")}
        assert interface == nm + ".Device"
        return {"State": dbus.UInt32(Path("nm-state").read_text().strip())}

    @dbus.service.method(dbus.PROPERTIES_IFACE, "ss", "v")
    def Get(self, interface, name):
        return self.GetAll(interface)[name]

    @dbus.service.signal(nm + ".Device", "uuu")
    def StateChanged(self, new, old, reason):
        pass

manager = Manager(bus, root)
station = Station(bus, device)
ap = AccessPoint(bus, ap_path)
os.environ["DBUS_SYSTEM_BUS_ADDRESS"] = os.environ["DBUS_SESSION_BUS_ADDRESS"]
os.environ["XAX_TEST_PRIVATE_NM"] = "1"
loop = GLib.MainLoop()
def step():
    if process.poll() is not None:
        loop.quit()
        return False
    if Path("transition").exists():
        old = int(Path("nm-state").read_text())
        for new in map(int, Path("transition").read_text().split()):
            Path("nm-state").write_text(str(new))
            station.StateChanged(new, old, 0)
            old = new
        Path("transition").unlink()
    if Path("activate").exists():
        Path("activate").unlink()
        Path("nm-state").write_text("40")
        station.StateChanged(40, 30, 0)
    if Path("stop-manager").exists():
        Path("stop-manager").unlink()
        bus.release_name(nm)
    return True
for case in ["interface::tests::live_ap_yields_to_activation",
             "nm::tests::live_controller_reconnect", "nm::tests::shared_auto_connect"]:
    test = "session::wifi::" + case
    Path("startup").write_text("starting")
    process = subprocess.Popen(["./scan-test", "--ignored", "--exact", test])
    GLib.timeout_add(10, step)
    loop.run()
    assert process.wait() == 0 and Path("startup").read_text() == "started"
PY
echo 5 > /sys/class/net/wl-card/phy80211/index
echo 1 > /sys/class/net/wl-card/carrier
echo 100 > nm-state
echo /org/freedesktop/NetworkManager/ActiveConnection/8 > activation
trial=session::wifi::diagnose::observer::tests::observer_handoff
./scan-test --list --ignored --exact "$trial" | grep -Fxq "$trial: test"
mkdir -p /run/current-system/sw/bin
cp /usr/bin/nmcli /run/current-system/sw/bin/nmcli
mv /usr/bin/nmcli /usr/bin/nmcli-test
# The observer cannot depend on terminal progress between disconnect and rejoin.
XAX_TEST_OBSERVER=yes ./scan-test --ignored --exact "$trial" --nocapture | tee observer-output
if grep -Fq 'NetworkManager' observer-output; then exit 1; fi
mv /usr/bin/nmcli-test /usr/bin/nmcli
rmdir /run/NetworkManager/devices /run/NetworkManager
echo 1 > /sys/class/net/wl-card/carrier
if fail_switch=yes xax wifi mode dedicated; then exit 1; fi
test "$(xax wifi mode)" = shared
xax wifi mode dedicated
xax wifi status | grep -F 'waiting for Wi-Fi to disconnect'
xax wifi mode dedicated
test "$(grep -c '^try-restart xax-wifi@' log)" = 2
xax wifi off
test "$(xax wifi mode)" = dedicated
xax wifi on wl-card 2>warning | grep 'dedicated'
grep -q 'Dedicated mode waits' warning
xax wifi mode shared
test "$(xax wifi mode)" = shared
test ! -e nm-changes
service_state=failed xax wifi status | grep -F 'stopped after Wi-Fi reception stalled'
mkdir /sys/class/net/wl-card/phy80211/rfkill0
echo 1 > /sys/class/net/wl-card/phy80211/rfkill0/soft
xax wifi status | grep -F 'unblocked'
mv /tmp/receiver "$usb"
if xax status --json | grep -F '"port":"wifi:wl-card"'; then exit 1; fi
# Simulate ExecStopPost after the service died while holding this station.
export RUNTIME_DIRECTORY=/run/xax-wifi-wl-card
mkdir -m 0700 "$RUNTIME_DIRECTORY"
echo 5 > /sys/class/net/wl-card/phy80211/index
# The shared stop hook must only release the original network. Never
# request a return roam, read credentials, or edit a NetworkManager profile.
cat > /usr/bin/busctl <<'EOF'
#!/bin/bash
set -eu
[[ $1 == --system && $2 == --auto-start=no && $3 == --timeout=3 ]]
shift 3
case "$*" in
    'call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus GetNameOwner s fi.w1.wpa_supplicant1')
        echo "s \"$owner\"" ;;
    "call :1.8 /fi/w1/wpa_supplicant1 fi.w1.wpa_supplicant1 GetInterface s wl-card")
        echo "o \"$interface\"" ;;
    "get-property :1.8 $interface fi.w1.wpa_supplicant1.Interface CurrentNetwork")
        [[ ! -e /tmp/no-current ]] || exit 1
        echo "o \"$current\"" ;;
    "get-property :1.8 $interface fi.w1.wpa_supplicant1.Interface Scanning")
        if [[ -e /tmp/list-refresh ]]; then echo 'b true'; else echo 'b false'; fi ;;
    "call :1.8 $interface fi.w1.wpa_supplicant1.Interface AbortScan")
        [[ -e /tmp/list-refresh && ! -e /tmp/no-abort ]] || exit 1
        unlink /tmp/list-refresh
        echo abort >> /tmp/play-aborts ;;
    "call :1.8 $interface fi.w1.wpa_supplicant1.Interface Roam s 02:00:00:00:00:02")
        [[ -f /tmp/roam-aps ]] || exit 99
        echo requested >> /tmp/roams
        if [[ -e /tmp/other-ap ]]; then
            echo '*:5805 MHz:80:413AFF:WPA3:02:00:00:00:00:04' > /tmp/roam-aps
        elif grep -q '^\*:24' /tmp/roam-aps; then
            echo '*:5220 MHz:65:413AFF:WPA2 WPA3:02:00:00:00:00:02' > /tmp/roam-aps
        else
            echo '*:2437 MHz:93:413AFF:WPA3:02:00:00:00:00:03' > /tmp/roam-aps
        fi ;;
    "get-property :1.8 $interface fi.w1.wpa_supplicant1.Interface State")
        if [[ -e /tmp/associating ]]; then
            unlink /tmp/associating
            echo 's "associating"'
        else
            echo 's "completed"' >> /tmp/completions
            echo 's "completed"'
        fi ;;
    "get-property :1.8 $interface fi.w1.wpa_supplicant1.Interface Networks")
        [[ -n ${networks:-} ]] || exit 1
        echo "$networks" ;;
    "get-property :1.8 /fi/w1/wpa_supplicant1 fi.w1.wpa_supplicant1 Interfaces")
        [[ -n ${interfaces:-} ]] || { echo "Access denied" >&2; exit 1; }
        echo "$interfaces" ;;
    "--json=short get-property :1.8 $interface/Networks/1 fi.w1.wpa_supplicant1.Network Properties")
        [[ -e /tmp/bgscan ]] || exit 1
        printf '{"type":"a{sv}","data":{"bgscan":{"type":"s","data":"\\"%s\\""}}}\n' "$(< /tmp/bgscan)" ;;
    "set-property :1.8 $interface/Networks/1 fi.w1.wpa_supplicant1.Network Properties a{sv} 1 bgscan s simple:30:-65:86400")
        [[ ! -e /tmp/reject-scan && $(< /tmp/bgscan) == simple:30:-65:300 ]] || exit 1
        grep -q '"bgscan":{' "$RUNTIME_DIRECTORY/shared" || exit 1
        echo simple:30:-65:86400 > /tmp/bgscan ;;
    "set-property :1.8 $interface/Networks/1 fi.w1.wpa_supplicant1.Network Properties a{sv} 1 bgscan s simple:30:-65:300")
        [[ ! -e /tmp/reject-scan && $(< /tmp/bgscan) == simple:30:-65:86400 ]] || exit 1
        echo simple:30:-65:300 > /tmp/bgscan ;;
    "set-property :1.8 $interface/Networks/1 fi.w1.wpa_supplicant1.Network Properties a{sv} 1 bssid s any")
        [[ ! -e /tmp/reject-release ]] || exit 1
        [[ ! -e /sys/class/net/xax5ap && ! -e /sys/class/net/xax5rx ]] || exit 1
        echo release >> /tmp/unpinned ;;
    *) exit 99 ;;
esac
EOF
chmod +x /usr/bin/busctl
export interface=/fi/w1/wpa_supplicant1/Interfaces/3
export owner=:1.8 current=$interface/Networks/1
active=/org/freedesktop/NetworkManager/ActiveConnection/8
echo "$active" > activation
echo simple:30:-65:300 > bgscan
trial=session::wifi::roam::tests::shared_scan_lifecycle
./scan-test --list --ignored --exact "$trial" | grep -Fxq "$trial: test"
./scan-test --ignored --exact "$trial"
echo "$active" > activation
# A 6 GHz roam can settle on channel 6 while the carrier stays up.
# Replan there without a second request, forced scan, pin or return roam.
trial=session::wifi::roam::tests::shared_roam_lands_on_another_channel
./scan-test --list --ignored --exact "$trial" | grep -Fxq "$trial: test"
./scan-test --ignored --exact "$trial"
[[ $(< roams) == requested && -s completions && ! -e associating && ! -e scans ]]
test ! -e "$RUNTIME_DIRECTORY/shared"
test ! -e nm-changes
unlink roam-aps
unlink roams
# No forced scan or BSSID lock during a live 2.4 GHz to 5 GHz handoff.
trial=session::wifi::roam::tests::optional_five_ghz_roam_preserves_the_activation_and_profile
./scan-test --list --ignored --exact "$trial" | grep -Fxq "$trial: test"
./scan-test --ignored --exact "$trial"
unlink roam-aps
# Recover a direct session without changing its BSSID, and never overwrite
# a replacement scan policy, supplicant object, or NetworkManager activation.
scan_restore() {
    cat > "$RUNTIME_DIRECTORY/shared" <<EOF
{"parent":23,"phy":5,"activation":"$active","power_save":false,"network":null,"bgscan":{"owner":":1.8","interface":"$interface","path":"$interface/Networks/1"}}
EOF
    xax wifi restore wl-card
    test ! -e "$RUNTIME_DIRECTORY/shared"
}
echo simple:30:-65:86400 > bgscan
owner=:1.9 scan_restore
current=$interface/Networks/2 scan_restore
echo "${active}9" > activation
scan_restore
echo "$active" > activation
[[ $(< bgscan) == simple:30:-65:86400 ]]
echo simple:10:-80:90 > bgscan
scan_restore
[[ $(< bgscan) == simple:10:-80:90 ]]
echo simple:30:-65:86400 > bgscan
touch reject-scan
if scan_restore; then exit 1; fi
test -e "$RUNTIME_DIRECTORY/shared"
rm reject-scan
xax wifi restore wl-card
[[ $(< bgscan) == simple:30:-65:300 ]]
test ! -e "$RUNTIME_DIRECTORY/shared"
test ! -e unpinned
rm bgscan
shared_restore() {
    cat > "$RUNTIME_DIRECTORY/shared" <<EOF
{"parent":23,"phy":5,"activation":"$active","power_save":false,"network":{"owner":":1.8","interface":"$interface","path":"$interface/Networks/1"}}
EOF
    xax wifi restore wl-card
    test ! -e "$RUNTIME_DIRECTORY/shared"
}
owner=:1.9 shared_restore
current=$interface/Networks/3 shared_restore
echo "${active}9" > activation
shared_restore
echo "$active" > activation
echo 6 > /sys/class/net/wl-card/phy80211/index
shared_restore
test ! -e unpinned
echo 5 > /sys/class/net/wl-card/phy80211/index
# NetworkManager can remove the supplicant interface before the sleep hook.
# Query failure alone must never discard a retryable recovery record.
echo '' > activation
touch no-current
for reply in '' 'as 0' 'ao 1' 'ao 1 "invalid"' "ao 1 \"$interface\""; do
    if interfaces="$reply" shared_restore; then exit 1; fi
    test -e "$RUNTIME_DIRECTORY/shared"
done
interfaces="ao 1 \"${interface}0\"" shared_restore
rm no-current
# The old network can also disappear between CurrentNetwork and the release.
touch reject-release
if networks="ao 1 \"$current\"" shared_restore; then exit 1; fi
test -e "$RUNTIME_DIRECTORY/shared"
networks='ao 0' shared_restore
rm reject-release
test ! -e unpinned
echo "$active" > activation
# A failed cleanup is retryable and retains its original ownership record.
touch reject-release
if shared_restore; then exit 1; fi
test -e "$RUNTIME_DIRECTORY/shared"
test ! -e unpinned
rm reject-release
xax wifi restore wl-card
test ! -e "$RUNTIME_DIRECTORY/shared"
[[ $(< unpinned) == release ]]
rm unpinned
# A transient query failure can recover, but a replacement activation
# while retrying must never inherit the old cleanup.
touch fail-once
shared_restore
[[ $(< unpinned) == release ]]
rm unpinned
touch fail-once replace
shared_restore
test ! -e unpinned
rm replace
echo "$active" > activation
# An NM outage must not strand the original supplicant network on 5 GHz.
# Other query failures cannot establish ownership.
if nm_error=1 shared_restore; then exit 1; fi
test -e "$RUNTIME_DIRECTORY/shared"
nm_error=8 owner=:1.9 shared_restore
test ! -e unpinned
nm_error=8 shared_restore
[[ $(< unpinned) == release ]]
rm unpinned
# The socket owner died, but kernel interface removal is asynchronous.
# A slow AP teardown must finish before we release the station restriction.
mkdir /sys/class/net/{xax5ap,xax5rx}
(sleep 0.1; rmdir /sys/class/net/xax5rx; sleep 0.1; rmdir /sys/class/net/xax5ap) &
removal=$!
shared_restore
wait "$removal"
xax wifi restore wl-card
[[ $(< unpinned) == release ]]
echo '' > activation
current=/ shared_restore
[[ $(wc -l < unpinned) == 2 ]]
echo '10 (unmanaged)' > nm-state
xax wifi restore wl-card
# An interrupted dedicated run may have released an idle station slot.
# Refuse to touch a connected, managed or replacement station. A matching
# station that is already up only needs the cleanup marker removed.
station_path=/sys/class/net/wl-card
echo 0 > "$station_path/phy80211/rfkill0/soft"
echo 0 > "$station_path/phy80211/rfkill0/hard"
echo 0x1 > "$station_path/flags"
mkdir -p /run/NetworkManager/devices
lowered="$RUNTIME_DIRECTORY/lowered"
echo -n '23 5' > "$lowered"
if xax wifi restore wl-card; then exit 1; fi
echo 0 > "$station_path/carrier"
echo '30 (disconnected)' > nm-state
if xax wifi restore wl-card; then exit 1; fi
echo '10 (unmanaged)' > nm-state
for stale in '22 5' '23 4'; do
    echo -n "$stale" > "$lowered"
    if xax wifi restore wl-card; then exit 1; fi
done
echo -n '23 5' > "$lowered"
xax wifi restore wl-card
test ! -e "$lowered"
rmdir /run/NetworkManager/devices /run/NetworkManager
restore() {
    echo "$1" > "$RUNTIME_DIRECTORY/paused"
    xax wifi restore wl-card
    test ! -e "$RUNTIME_DIRECTORY/paused"
}
restore 22  # name reused by a different device
restore '23 4'  # same interface index, different radio
echo '30 (disconnected)' > nm-state
restore 23
test ! -e nm-changes
echo '10 (unmanaged)' > nm-state
restore '23 5'
[[ $(< nm-changes) == reset ]]
rm nm-changes
restore 23
[[ $(< nm-changes) == reset ]]
mv /sys/class/net/wl-card/phy80211 /tmp/old-radio
restore 23  # replacement is not a wireless device
mv /sys/class/net/wl-card /tmp/unplugged
restore 23
[[ $(< nm-changes) == reset ]]
xax wifi off
xax wifi off
xax wifi status | grep 'is off'
/usr/bin/systemctl --root=/ --runtime enable --quiet xax-wifi@wl2.service
xax wifi off
test ! -L /run/systemd/system/multi-user.target.wants/xax-wifi@wl2.service
test ! -L /run/systemd/system/sys-subsystem-net-devices-wl2.device.wants/xax-wifi@wl2.service
if grep -E 'wlan0|wlan1|xax@' log; then exit 1; fi
# The watcher acknowledges its own stop. The diagnostic must wait for
# ExecStopPost, then start exactly the unit that released the port.
mkdir -p /run/systemd/system
cat > bin/systemctl <<'EOF'
#!/bin/bash
set -eu
[[ ${!#} == "$XAX_EXPECT_UNIT" ]]
case $1 in
    show)
        [[ "$*" == *ActiveState* && "$*" == *MainPID* ]]
        if [[ ! -e /tmp/offered ]]; then
            touch /tmp/offered
            echo ActiveState=active
            echo MainPID=$PPID
        elif [[ ! -e /tmp/stopping ]]; then
            touch /tmp/stopping
            echo ActiveState=deactivating
            echo MainPID=0
        else
            touch /tmp/inactive
            case $XAX_TEST_HANDOFF in
                off|switch)
                    xax wifi off >&2
                    if [[ $XAX_TEST_HANDOFF == switch ]]; then
                        /usr/bin/systemctl --root=/ --runtime enable --quiet xax-wifi@wl2.service
                    fi ;;
                failed-query) exit 1 ;;
                unreadable)
                    wants=/etc/systemd/system/multi-user.target.wants
                    mv "$wants" "$wants.saved"
                    touch "$wants" ;;
            esac
            echo ActiveState=inactive
            echo MainPID=0
        fi ;;
    disable)
        [[ $2 == --now && $3 == xax-wifi@wlsim.service ]]
        if flock -n /run/xax-install.lock true; then exit 1; fi
        exec /usr/bin/systemctl --root=/ disable "$3" ;;
    start)
        [[ -e /tmp/inactive && ! -e /tmp/restarted ]]
        if flock -n /run/xax-install.lock true; then exit 1; fi
        touch /tmp/restarted ;;
    *) exit 99 ;;
esac
EOF
trial=session::wifi::diagnose::suite::tests::idle_service_handoff
export XAX_EXPECT_UNIT XAX_TEST_HANDOFF
wants=/etc/systemd/system/multi-user.target.wants
for XAX_TEST_HANDOFF in manual receiver enabled failed-query unreadable off switch; do
    XAX_EXPECT_UNIT=xax-wifi@wlsim.service
    case $XAX_TEST_HANDOFF in
        receiver) XAX_EXPECT_UNIT=$(systemd-escape --path --template=xax@.service "$usb") ;;
        enabled|switch) /usr/bin/systemctl --root=/ enable --quiet "$XAX_EXPECT_UNIT" ;;
    esac
    XAX_TEST_PRIVATE_SERVICE=1 ./scan-test --ignored --exact "$trial"
    case $XAX_TEST_HANDOFF in
        manual|receiver|enabled) test -e /tmp/restarted ;;
        *) test ! -e /tmp/restarted ;;
    esac
    case $XAX_TEST_HANDOFF in
        unreadable) rm "$wants"; mv "$wants.saved" "$wants" ;;
        off|switch) test ! -L "$wants/$XAX_EXPECT_UNIT" ;;
    esac
    rm -f /tmp/{offered,stopping,inactive,restarted}
done
test -L /run/systemd/system/multi-user.target.wants/xax-wifi@wl2.service
echo 'Wi-Fi toggle passed.'
TEST
