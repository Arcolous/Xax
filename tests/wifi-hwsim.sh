#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# --check uses recorded packets only. --vm is for a disposable Linux guest.
set -euo pipefail
export LC_ALL=C
shopt -s nullglob

die() { echo "$*" >&2; exit 1; }
if [[ $# == 1 && $1 == --check ]]; then
    cd -- "$(dirname -- "$0")/.."
    exec cargo test --offline --locked --bin xax session::wifi::
fi
[[ ${1:-} == --vm && ( $# == 1 || $# == 3 ) ]] ||
    die "Usage: $0 --check | --vm [PATH_TO_XAX PATH_TO_TEST_BINARY]"
radios=(/sys/class/ieee80211/*)
(( ${#radios[@]} == 0 )) || die "Refusing to run with existing radios"
[[ ! -d /sys/module/mac80211_hwsim && ! -d /run/NetworkManager/devices ]] ||
    die "Needs an unused simulator and an unmanaged guest"
for tool in modprobe hostapd ip iw timeout; do
    command -v "$tool" >/dev/null || die "Missing $tool"
done
if [[ $# == 1 ]]; then
    (( EUID != 0 )) || die "Build as a regular user in the guest or supply both binaries"
    cd -- "$(dirname -- "$0")/.."
    cargo build --locked --bin xax
    runner=$(cargo test --locked --bin xax --no-run --message-format=json-render-diagnostics | python3 -c '
import json, sys
test, = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "xax"]
print(test)')
    exec sudo bash tests/wifi-hwsim.sh --vm "${CARGO_TARGET_DIR:-target}/debug/xax" "$runner"
fi
(( EUID == 0 )) || die "Needs root inside the guest"
[[ -x $2 && -x $3 ]] || die "Expected Xax and its test executable"
xax=$2
trial=session::wifi::tests::linux_wifi_hwsim_status
"$3" --ignored --list --exact "$trial" | grep -Fxq "$trial: test"

dir=$(mktemp -d)
cleanup() {
    if [[ -n ${test_pid:-} ]]; then
        kill "$test_pid" 2>/dev/null || true
        wait "$test_pid" 2>/dev/null || true
    fi
    if [[ -n ${host_pid:-} ]]; then
        kill "$host_pid" 2>/dev/null || true
        wait "$host_pid" 2>/dev/null || true
    fi
    if [[ -n ${dummy:-} ]]; then ip link del "$dummy"; fi
    if [[ ${loaded:-} == yes ]]; then modprobe -r mac80211_hwsim; fi
    rm -rf "$dir"
}
trap cleanup EXIT
modprobe mac80211_hwsim radios=2
loaded=yes
radios=(/sys/class/ieee80211/*)
(( ${#radios[@]} == 2 )) || die "Expected two simulated radios"
stations=()
for radio in "${radios[@]}"; do
    [[ $(readlink -f "$radio/device/driver") == */mac80211_hwsim ]] || die "Unexpected driver"
    devices=("$radio"/device/net/*)
    (( ${#devices[@]} == 1 )) || die "Expected a single station on $radio"
    stations+=("${devices[0]##*/}")
done
station=${stations[0]}
router=${stations[1]}
phy=$(<"${radios[0]}/index")
ap=xax${phy}ap
monitor=xax${phy}rx
parent=$(<"/sys/class/net/$station/ifindex")

check_parent() {
    [[ $(<"/sys/class/net/$station/ifindex") == "$parent" ]] || die "Station replaced"
    iw dev "$station" info | grep -q 'type managed'
}
check_shared() {
    iw dev "$station" link | grep -q 'freq: 2412'
    [[ $(<"/sys/class/net/$station/carrier_changes") == "$changes" ]] || die "Station disconnected"
}
check_radio() {
    timeout 15 "$xax" wifi test-radio "$station" "$@" &
    test_pid=$!
    for ((i = 0; i < 150; ++i)); do
        if [[ -e /sys/class/net/$monitor ]] && iw dev "$ap" info | grep -q 'channel 1 '; then
            break
        fi
        kill -0 "$test_pid" 2>/dev/null || break
        sleep 0.02
    done
    iw dev "$ap" info | grep -q 'type AP'
    iw dev "$ap" info | grep -q 'channel 1 '
    iw dev "$monitor" info | grep -q 'type monitor'
    check_parent
    if [[ $1 == --share ]]; then check_shared; fi
    wait "$test_pid"
    test_pid=
    [[ ! -e /sys/class/net/$monitor && ! -e /sys/class/net/$ap ]] || die "Leaked temporary interface"
    check_parent
    if [[ $1 == --share ]]; then check_shared; fi
}

"$xax" wifi probe "$station" --channel 1
check_radio --channel 1

# Force NEW_INTERFACE to fail after the AP was created. Its owning
# socket must release the AP and leave the colliding device intact.
ip link add "$monitor" type dummy
dummy=$monitor
collision=$(<"/sys/class/net/$monitor/ifindex")
if timeout 15 "$xax" wifi test-radio "$station" --channel 1 >"$dir/error" 2>&1; then
    die "Unexpectedly accepted an occupied monitor name"
fi
grep -q 'cannot add companion monitor' "$dir/error" || { cat "$dir/error"; exit 1; }
for ((i = 0; i < 100; ++i)); do
    [[ -e /sys/class/net/$ap ]] || break
    sleep 0.02
done
[[ ! -e /sys/class/net/$ap && $(<"/sys/class/net/$monitor/ifindex") == "$collision" ]] ||
    die "Failed to unwind a partial startup"
check_parent
ip link del "$dummy"
dummy=

cat >"$dir/router.conf" <<EOF
interface=$router
driver=nl80211
ssid=xax-hwsim
hw_mode=g
channel=1
beacon_int=100
EOF
hostapd "$dir/router.conf" >"$dir/router.log" 2>&1 &
host_pid=$!
for ((i = 0; i < 100; ++i)); do
    grep -q AP-ENABLED "$dir/router.log" && break
    sleep 0.05
done
grep -q AP-ENABLED "$dir/router.log" || { cat "$dir/router.log"; exit 1; }
iw dev "$router" interface add sim-peer type monitor
ip link set sim-peer up
XAX_HWSIM="$station" XAX_HWSIM_ROUTER="$router" XAX_HWSIM_PEER=sim-peer \
    timeout 15 "$3" --ignored --exact "$trial" --nocapture
iw dev sim-peer del
check_parent
ip link set "$station" up
timeout 15 iw dev "$station" connect -w xax-hwsim 2412
changes=$(<"/sys/class/net/$station/carrier_changes")
check_shared
check_radio --share
echo "Simulated dedicated, failed startup and shared radio checks passed."
