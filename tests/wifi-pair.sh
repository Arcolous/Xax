#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Isolate a pairing by default. Only --enroll uses the real writable profile.
# Build as the ordinary user. Only the radio and service need administrator access.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
if [[ $# == 1 && $1 == --check ]]; then
    check=true
elif [[ $# == 2 && $EUID != 0 && $1 =~ ^[[:alnum:]_][[:alnum:]_.-]{0,14}$ &&
    $2 =~ ^(--enroll|--share|--restore|--new-address|--observe|--prepared|--reference|--timing|--qos|--qos-long|--monitor-first|--silent|1|6|11|36|40|44|48|149|153|157|161|165)$ ]]; then
    check=false
    wifi=$1
    mode=$2
else
    echo "Usage: bash tests/wifi-pair.sh --check | INTERFACE {--enroll | --share | --restore | --new-address | --observe | --prepared | --reference | --timing | --qos | --qos-long | --monitor-first | --silent | CHANNEL}" >&2
    exit 2
fi
if [[ ${mode:-} == --enroll ]]; then
    cargo build --offline --locked --release --bin xax
    echo "This will pair a controller with the normal writable Xax profile."
else
    runner=$(cargo test --offline --locked --release --bin xax --no-run --message-format=json-render-diagnostics | python3 -c '
import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "xax"]
if len(paths) != 1:
    sys.exit("Could not identify the Xax test executable.")
print(paths[0])')
    trial=session::wifi::pairing_lab::isolated_enrollment
    "$runner" --ignored --list --exact "$trial" | grep -Fxq "$trial: test"
    if $check; then
        exec "$runner" pairing_retry pairing_station pairing_monitor duplicate_pairing_status \
            explicit_delivery_failures missed_pairing_ pairing_lab:: pairing_feedback \
            intel_first_ intel_unconfirmed_ intel_early_ session::wifi::tests::enrollment:: \
            extended_gamepad xbox_queued_data v2_enrollment_and_idle_reconnect \
            encryption_feedback feedback::tests:: timing::tests:: diagnostic_setup_ diagnose:: padded_identify generic_ht_vht \
            monitor_rejections rejected_data_does interface::report:: report_applies_each netlink::extack:: \
            session::wifi::hardware:: session::wifi::tests::uapsd:: intel_controller_delivery intel_report \
            session::wifi::tests::adaptation:: session::wifi::adaptive::
    fi
fi
if [[ ! -d /sys/class/net/$wifi/phy80211 || -e /run/xax-sleep ]]; then
    echo "Need an awake computer and a Wi-Fi station." >&2
    exit 1
fi
unit=$(systemd-escape --template=xax-wifi@.service "$wifi")
. packaging/layout.sh
port=wifi:$wifi
usb_unit=
node=
if [[ $mode == --observe || $mode == --prepared || $mode == --reference || $mode == --timing || $mode == --qos || $mode == --qos-long ]]; then
    receivers=()
    for dev in /sys/bus/usb/devices/*; do
        if [[ -r $dev/idVendor && $(< "$dev/idVendor") == 045e && $(< "$dev/idProduct") =~ ^02(e6|fe)$ ]]; then
            receivers+=("$dev")
        fi
    done
    if [[ ${#receivers[@]} != 1 ]]; then
        echo "Connect exactly one original or slim Xbox receiver for this trial." >&2
        exit 1
    fi
    port=${receivers[0]##*/}
    device=$(realpath -e "${receivers[0]}")
    usb_unit=$(systemd-escape --path --template=xax@.service "$device")
    node=$(< "$device/devnum")
    if [[ ! "$device/$port:1.0/driver" -ef /sys/bus/usb/drivers/mt76x2u ]] ||
       ! systemctl is-active --quiet "$usb_unit"; then
        echo "Wait for the Xbox receiver to come online with mt76x2u and Xax." >&2
        exit 1
    fi
    if [[ $mode == --reference ]]; then
        echo "The Xbox receiver will pair at its original address. The computer card will listen."
    else
        echo "The Xbox USB receiver will listen passively."
    fi
    echo "Leave the receiver connected during the test."
else
    echo "Keep Xbox receivers unplugged."
fi
idle() {
    "$binary" status --port "$port" --json | python3 -c '
import json, sys
a, = json.load(sys.stdin)["adapters"]
if not (a["port"] == sys.argv[1] and a["online"] and a["transport"] == "wifi"
        and a["connected"] == 0 and not a["devices"] and not a["pairing"]
        and (a.get("pairing_feedback") or {}).get("state") not in ["verifying", "awaiting_approval"]):
    sys.exit("Turn off all controllers and close pairing before starting this test.")
' "$port"
}
if ! systemctl is-active --quiet "$unit"; then
    echo "This trial requires the active Xax card service with a saved controller." >&2
    exit 1
fi
idle
if [[ $mode == --qos || $mode == --qos-long ]]; then
    echo "Leave controllers off. Pairing stays closed. Testing empty replies and Identify frames to the USB monitor only."
    if [[ $mode == --qos-long ]]; then
        echo "The longer trial sends up to 400 frames over at most 65 seconds."
    fi
elif [[ $mode == --timing ]]; then
    echo "Leave controllers off. Pairing stays closed. Comparing the USB radio with a reserved address that has no listener."
else
    echo "Leave controllers off until pairing opens."
fi
echo "Sharing can interrupt Wi-Fi. Keep independent access to this computer."
if [[ $mode == --new-address || $mode == --observe || $mode == --prepared ]]; then
    echo "This trial uses a new temporary Xbox receiver address. Saved Xax records stay untouched."
    echo "The controller may remember this address even if the test fails. Use --restore with the controller off if you need to pair it back."
fi
sudo -v
idle
log=$(mktemp target/wifi-pair-XXXXXXXX.log)
echo "Test log at $log"
restore() {
    trap - EXIT
    if [[ -n ${opener:-} ]] && jobs -pr | grep -Fxq "$opener"; then
        kill "$opener" 2>/dev/null || true
        wait "$opener" 2>/dev/null || true
    fi
    local failed=0
    if [[ -n $usb_unit && -r $device/devnum && $(< "$device/devnum") == "$node" ]]; then
        sudo systemctl start "$usb_unit" || failed=1
    fi
    if sudo systemctl start "$unit" && (( ! failed )); then
        echo "Restarted $unit. Check xax wifi status." | tee -a "$log"
        if [[ $mode == --new-address || $mode == --observe || $mode == --prepared ]]; then
            echo "The temporary receiver is gone. Switch the pad off, then power it on normally without sync."
            echo "If it cannot reconnect, turn it off and unplug any USB receiver. Pair back with"
            printf '  bash %q %q --restore\n' "$PWD/tests/wifi-pair.sh" "$wifi"
        fi
    else
        echo "Service restart failed. Check $unit $usb_unit." | tee -a "$log" >&2
        exit 1
    fi
}
trap restore EXIT
trap 'exit 130' INT TERM HUP
sudo systemctl stop "$unit"
if [[ -n $usb_unit ]]; then
    [[ $(< "$device/devnum") == "$node" && ! -e /run/xax-sleep ]] || exit 1
    sudo systemctl stop "$usb_unit"
fi
if [[ $mode == --enroll ]]; then
    echo "At 'Pairing open', turn on the unpaired pad, hold sync until it flashes rapidly and move a stick."
    echo "After the test, Ctrl-C returns to the installed service."
    (
        for _ in {1..120}; do
            if grep -Fq "Pair with xax pair --wait --port wifi:$wifi" "$log"; then
                exec target/release/xax pair --port "wifi:$wifi"
            fi
            sleep 0.25
        done
        echo "The session never became ready. Press Ctrl-C to restore the installed service." >&2
    ) &
    opener=$!
    sudo target/release/xax wifi run "$wifi" --auto 2>&1 | (trap '' INT; exec tee "$log")
    exit
fi
sudo env XAX_PAIR_WIFI="$wifi" XAX_PAIR_MODE="$mode" XAX_PAIR_PORT="$port" XAX_PAIR_DEVNUM="$node" "$runner" \
    --ignored --exact "$trial" --nocapture --test-threads=1 2>&1 | (trap '' INT; exec tee "$log")
