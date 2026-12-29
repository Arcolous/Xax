#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Privileged part of the two RAM tests. Never displace a live driver.
set -euo pipefail
if (( EUID != 0 || $# != 3 )) || [[ ! $1 =~ ^[0-9]+-[0-9]+(\.[0-9]+)*$ || ! -x $2 ||
    ( $3 != ram-test && $3 != usb-test ) ]]; then
    echo "Use tests/wake-listener.sh with --ram-test or --usb-test as your normal user." >&2
    exit 2
fi
port=$1
runner=$2
device=/sys/bus/usb/devices/$port
if [[ -e $device || -e /run/xax-sleep ]]; then
    echo "Start with the original adapter unplugged and the computer awake." >&2
    exit 1
fi
if compgen -G '/sys/bus/usb/drivers/mt76x2u/*:*' >/dev/null ||
    [[ -d /sys/module/mt76x2u && $(< /sys/module/mt76x2u/refcnt) != 0 ]]; then
    echo "Another device uses the USB driver. No changes made." >&2
    exit 1
fi
original() {
    [[ -r $device/idProduct && $(< "$device/idVendor") == 045e &&
        $(< "$device/idProduct") == 02e6 ]]
}
reload=false
mkdir -p /run/udev/rules.d
rule=$(mktemp /run/udev/rules.d/80-mt76-xax-XXXXXXXX.rules)
restore() {
    trap '' INT TERM HUP
    # Do not let Linux probe a warm chip running the RAM test.
    if original; then
        echo "Unplug the Xbox adapter now. Wait for the restoration message."
        while original; do sleep 0.1; done
    fi
    rm -f -- "$rule"
    udevadm control --reload
    if "$reload"; then modprobe mt76x2u; fi
    echo "Removed the temporary rule and restored the USB module state. You can reconnect the adapter."
}
trap restore EXIT
trap 'exit 130' INT TERM HUP
# Ordered after 80-drivers.rules and before 80-xax.rules. Only this model
# and port bypass the kmod autoload and the normal Xax startup request.
cat > "$rule" <<RULE
ACTION!="remove", SUBSYSTEM=="usb", KERNEL=="$port", ATTR{idVendor}=="045e", ATTR{idProduct}=="02e6", ENV{.XAX_TRANSPORT}="ram-test"
ACTION=="add", SUBSYSTEM=="usb", KERNEL=="$port:1.0", ATTRS{idVendor}=="045e", ATTRS{idProduct}=="02e6", RUN{program}="/usr/bin/true"
RULE
udevadm verify "$rule"
udevadm control --reload
if [[ -d /sys/module/mt76x2u ]]; then
    rmmod mt76x2u
    reload=true
fi
echo "Connect the original Xbox adapter to port $port within 60 seconds."
for (( i=0; i<600; i++ )); do
    if [[ -r $device/idProduct ]]; then break; fi
    sleep 0.1
done
udevadm settle --timeout=10
if ! original || [[ -e $device/$port:1.0/driver || -e /run/xax-sleep ]]; then
    echo "No unbound original receiver found on this port. No upload attempted." >&2
    exit 1
fi
XAX_RAM_PORT=$port XAX_RAM_NODE=$(< "$device/devnum") XAX_RAM_MODE=$3 "$runner" \
    --exact radio::loader::ram::cold::cold_receiver_upload --ignored --nocapture
