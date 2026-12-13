#!/usr/bin/env bash
# Exercise the built CLI with fake hardware and real systemd enablement links.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
cargo build --locked
bwrap --unshare-user --uid 0 --gid 0 --unshare-pid --die-with-parent \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp --tmpfs /sys \
    --tmpfs /etc --tmpfs /usr/local --tmpfs /var/lib --ro-bind "$PWD" /tmp/src \
    --chdir /tmp -- bash -euo pipefail <<'TEST'
mkdir -p bin /sys/bus/usb/devices /sys/class/net /etc/systemd/system
install -m0644 src/packaging/{xax-wifi@.service,xax-gamepads.service} /etc/systemd/system/
touch /etc/systemd/system/multi-user.target
ln -s /tmp/src/target/debug/xax bin/xax
cat > bin/systemctl <<'EOF'
#!/bin/bash
set -eu
echo "$*" >> /tmp/log
case $1 in
    is-active) echo active ;;
    enable|disable)
        [[ $2 == --now && $3 == xax-wifi@*.service ]]
        exec /usr/bin/systemctl --root=/ "$1" "${@:3}" ;;
    *) exit 99 ;;
esac
EOF
chmod +x bin/systemctl
export PATH="/tmp/bin:$PATH"
xax wifi > overview
xax wifi status > status
grep -q 'is off' status
[[ $(wc -l < status) == 1 ]]
grep -Fxf status overview
grep -q 'sudo xax wifi on' overview
grep -q 'sudo xax wifi off' overview
grep -q '30 seconds' overview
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
    echo 1 > "$path/type"
    echo 1 > "$path/carrier"
}
station wlan0 "$usb/1-2:1.0"
if xax wifi on || xax wifi on wlan0; then exit 1; fi
test ! -e log
station wl-card /sys/devices/pci
xax wifi on 2>warning | grep 'standby, Xbox receiver preferred'
grep -q 'Warning.*wl-card' warning
grep -q 'No new pairing' warning
grep -q '30 seconds' warning
xax wifi > overview
grep 'on for wl-card' overview
grep -q 'sudo xax wifi off' overview
xax wifi on 2>/dev/null | grep 'on for wl-card'
station wlan1 /sys/devices/pci2
if xax wifi on wlan1; then exit 1; fi
xax wifi off
xax wifi status | grep 'is off'
if xax wifi on; then exit 1; fi
xax wifi on wl-card 2>/dev/null | grep 'on for wl-card'
test "$(cat /sys/class/net/wl-card/carrier)" = 1
mv /sys/class/net/wl-card /tmp/unplugged
xax wifi off
xax wifi off
xax wifi status | grep 'is off'
/usr/bin/systemctl --root=/ --runtime enable xax-wifi@wl2.service
xax wifi off
test ! -L /run/systemd/system/multi-user.target.wants/xax-wifi@wl2.service
if grep -E 'wlan0|wlan1|xax@' log; then exit 1; fi
echo 'Wi-Fi toggle passed.'
TEST
