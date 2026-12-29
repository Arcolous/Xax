#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Only --wifi-sleep, --wifi-pattern and --handoff-sleep wait for a manual suspend.
set -euo pipefail
port_pattern='^[0-9]+-[0-9]+(\.[0-9]+)*$'
channels='^(1|6|11|36|40|44|48|149|153|157|161|165)$'
handoff='^--handoff(-(reset|rebind|ram|rx|wake|sleep|return))?$'
if (( $# == 1 )) && [[ $1 == --check || $1 == --ram-check ]]; then
    mode=${1#--}
elif (( EUID != 0 && $# == 2 )) && [[ ( $1 == --wifi-observe || $1 == --wifi-sleep || $1 == --wifi-pattern ) && $2 =~ ^[[:alnum:]_][[:alnum:]_.-]{0,14}$ ]]; then
    mode=${1#--}
    wifi=$2
elif (( EUID != 0 && $# == 2 )) && [[ ( $1 == --ram-test || $1 == --usb-test ) && $2 =~ $port_pattern ]]; then
    mode=${1#--}
    port=$2
elif (( EUID != 0 && $# == 2 )) && [[ $1 == --inspect && $2 =~ $port_pattern ]]; then
    mode=inspect
    port=$2
elif (( EUID != 0 && $# == 3 )) && [[ $1 =~ $handoff &&
    $2 =~ $port_pattern && $3 =~ $channels ]]; then
    mode=${1#--}
    port=$2
    channel=$3
elif (( EUID != 0 && $# == 2 )) && [[ $1 =~ $port_pattern && $2 =~ $channels ]]; then
    mode=discovery
    port=$1
    channel=$2
else
    echo "Usage: bash tests/wake-listener.sh {--wifi-observe | --wifi-sleep | --wifi-pattern} INTERFACE" >&2
    echo "Usage: bash tests/wake-listener.sh --check | --inspect PORT | [--handoff | --handoff-reset | --handoff-rebind | --handoff-ram | --handoff-rx | --handoff-wake | --handoff-sleep | --handoff-return] PORT CHANNEL | --ram-check | --ram-test PORT | --usb-test PORT" >&2
    exit 2
fi
cd "$(dirname "$0")/.."
lab=session::wifi::interface::wake_lab
cfg=(--cfg xax_wake_lab)
sources=(firmware/wake/{listener,selftest,usb}.c)
ram=false
if [[ $mode == ram-* || $mode == usb-test || $mode == handoff-ram || $mode == handoff-rx || $mode == handoff-wake || $mode == handoff-sleep || $mode == handoff-return ]]; then
    ram=true
    bash firmware/wake/build.sh
    bash firmware/wake/build.sh --rx
    cfg+=(--cfg xax_wake_ram)
    export XAX_RAM_CODE="$PWD/target/wake/nds32/ram.text"
    export XAX_RAM_CONSTANTS="$PWD/target/wake/nds32/ram.constants"
    export XAX_RX_CODE="$PWD/target/wake/nds32/rx/ram.text"
    export XAX_RX_CONSTANTS="$PWD/target/wake/nds32/rx/ram.constants"
    if [[ $mode == ram-check ]]; then
        cmp "$XAX_RX_CODE" firmware/wake/mt76x2/ram.text
        cmp "$XAX_RX_CONSTANTS" firmware/wake/mt76x2/ram.constants
        echo "Bundled receiver image matches the cross-build."
    fi
fi
mkdir -p target/wake
temp=$(mktemp target/wake/build-XXXXXXXX)
trap 'rm -f -- "$temp"' EXIT
flags=(-std=c17 -Os -Wall -Wextra -Werror -pedantic)
cc "${flags[@]}" -DXAX_WAKE_RX "${sources[@]}" firmware/wake/rx.c tests/wake-rx.c -o "$temp"
"$temp"
# Cargo cannot track changes inside an external object. Key the link
# argument by its contents so edits to the C sources force a relink.
cc "${flags[@]}" -fPIC -ffreestanding -nostdlib -r "${sources[@]}" tests/wake-usb.c -o "$temp"
hash=$(sha256sum <"$temp")
object="$PWD/target/wake/${hash%% *}.o"
mv -f -- "$temp" "$object"
trap - EXIT
runner=$(cargo rustc --offline --locked --profile test --bin xax --message-format=json-render-diagnostics -- \
    "${cfg[@]}" -C "link-arg=$object" | python3 -c '
import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "xax"]
if len(paths) != 1:
    sys.exit("Could not identify the Xax test executable.")
print(paths[0])')
listed=$("$runner" --list "$lab")
for test_name in "${lab}::receiver_wake_"{inspect,discovery,handoff}; do
    grep -Fxq "$test_name: test" <<< "$listed"
done
offline=()
if [[ $mode != check && $mode != ram-check ]]; then
    offline+=(--quiet)
fi
"$runner" "${offline[@]}" "$lab" radio::loader::sample:: wake_handoff_
if [[ $mode == check ]]; then exit 0; fi
if [[ $mode == wifi-* ]]; then
    test_name=${lab}::${mode/-/_}
    grep -Fxq "$test_name: test" <<< "$listed"
    exec sudo env XAX_TEST_WIFI="$wifi" "$runner" --exact "$test_name" --ignored --nocapture
fi
if [[ $ram == true ]]; then
    test_name=radio::loader::ram::cold::cold_receiver_upload
    "$runner" --list --exact "$test_name" | grep -Fx "$test_name: test" >/dev/null
    "$runner" "${offline[@]}" 'radio::loader::ram::' 'wake_ram_upload'
    if [[ $mode == ram-check ]]; then exit 0; fi
    if [[ $mode != handoff-* ]]; then
        exec sudo bash tests/wake-ram.sh "$port" "$runner" "$mode"
    fi
fi
test_name=${lab}::receiver_wake_${mode%%-*}
device=$(realpath -e "/sys/bus/usb/devices/$port")
unit=$(systemd-escape --path --template=xax@.service "$device")
node=$(< "$device/devnum")
if [[ $(< "$device/idVendor") != 045e || $(< "$device/devnum") != "$node" ]]; then
    echo "Expected the same Xbox receiver on $port." >&2
    exit 1
fi
if [[ ! "$device/$port:1.0/driver" -ef /sys/bus/usb/drivers/mt76x2u ]]; then
    echo "The Xbox receiver on $port is not on mt76x2u. After a handoff test, unplug and reconnect it first." >&2
    exit 1
fi
if ! systemctl is-active --quiet "$unit"; then
    echo "Wait for xax status to show the receiver on $port online before starting this test." >&2
    exit 1
fi
if [[ $mode == inspect ]]; then
    exec sudo env XAX_TEST_PORT="$port" XAX_TEST_DEVNUM="$node" "$runner" \
        --exact "$test_name" --ignored --nocapture
fi
if [[ $mode == handoff* && ! $(< "$device/idProduct") =~ ^02(e6|fe)$ ]]; then
    echo "The handoff test requires an original or slim Xbox adapter." >&2
    exit 1
fi
if [[ $mode == handoff-sleep ]]; then
    wants=$(systemctl show -p Wants --value sleep.target)
    if [[ " $wants " != *" xax-sleep.service "* || ! -r /sys/power/suspend_stats/success ]]; then
        echo "This check requires Xax's installed sleep unit and Linux suspend counters." >&2
        exit 1
    fi
    echo "One manual sleep cycle. Only this dongle's wake setting will be temporarily enabled."
fi
. packaging/layout.sh
sudo -v
"$binary" status --port "$port" --json | python3 -c '
import json, sys
a, = json.load(sys.stdin)["adapters"]
if not (a["port"] == sys.argv[1] and a["online"] and a["transport"] == "wifi"
        and a["connected"] == 0 and not a["devices"] and not a["pairing"]):
    sys.exit("Turn off all controllers on this receiver and close pairing first.")
' "$port"
restore() {
    trap - EXIT
    if [[ ! -r $device/devnum ]]; then
        echo "The Xbox USB device disappeared. Unplug the adapter for five seconds, then reconnect it."
        return
    fi
    if [[ $(< "$device/devnum") != "$node" ]]; then
        echo "The USB device changed. Check xax status after the receiver reconnects."
        return
    fi
    if [[ $mode == handoff* && ! "$device/$port:1.0/driver" -ef /sys/bus/usb/drivers/mt76x2u ]]; then
        echo "Unplug the Xbox adapter now. Reconnect it to restart the installed service."
        return
    fi
    sudo systemctl start "$unit"
    echo "Restarted the Xax service on $port."
}
if [[ $(< "$device/devnum") != "$node" || -e /run/xax-sleep ]]; then
    echo "Receiver changed or sleep preparation started." >&2
    exit 1
fi
trap restore EXIT
trap 'exit 130' INT TERM HUP
sudo systemctl stop "$unit"
sudo env XAX_TEST_PORT="$port" XAX_TEST_CHANNEL="$channel" XAX_TEST_DEVNUM="$node" XAX_TEST_MODE="$mode" "$runner" \
    --exact "$test_name" --ignored --nocapture
restore
if [[ $mode == handoff-rebind || $mode == handoff-return ]]; then
    echo "Turn on one saved controller normally now."
elif [[ $mode == handoff-wake || $mode == handoff-sleep ]]; then
    echo "Leave the controller on while Xax reconnects."
elif [[ $mode == handoff* ]]; then
    exit 0
fi
echo "Waiting for the controller to reconnect. Move a stick once its light is solid."
python3 - "$binary" "$port" "$device/devnum" "$node" <<'PY'
import json, pathlib, subprocess, sys, time
binary, port, path, node = sys.argv[1:]
# A closed startup scan can visit twelve channels for two seconds each.
# Start the setup timer once, even if the device subsequently reconnects.
started = time.monotonic()
deadline = started + 30
associated = None
while time.monotonic() < deadline:
    if pathlib.Path(path).read_text().strip() != node:
        sys.exit("Receiver changed while checking input.")
    report = subprocess.check_output(
        [binary, "status", "--port", port, "--json"], timeout=2)
    adapter, = json.loads(report)["adapters"]
    now = time.monotonic()
    if now >= deadline:
        break
    if adapter["port"] == port and adapter["online"] and adapter["transport"] == "wifi":
        devices = adapter["devices"]
        if len(devices) > 1:
            sys.exit("Multiple controllers present. Cannot verify the single-controller test.")
        if len(devices) == 1:
            d = devices[0]
            if associated is None:
                associated = now
                deadline = now + 15
                print(f"Controller associated after {now - started:.1f} s on channel {adapter['channel']}. Waiting for encrypted input.", flush=True)
            if (d["state"] == "connected" and d["encrypted"]
                    and (d["wireless"] or {}).get("input_reports", 0)):
                print(f"Encrypted input arrived {now - associated:.1f} s after association.")
                sys.exit(0)
    time.sleep(0.25)
if associated is None:
    sys.exit("No controller associated within 30 seconds of restart.")
sys.exit("Controller associated after restart, but no encrypted input arrived within 15 seconds of association.")
PY
