#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Run a read-only check before temporarily handing the radio to the test.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
mode=${2:---probe}
if [[ $# -gt 2 || ! ${1:-} =~ ^[[:alnum:]_][[:alnum:]_.-]{0,14}$ ||
      ! $mode =~ ^--(probe|live)$ || $EUID == 0 ]]; then
    echo "Usage: bash tests/wifi-split.sh INTERFACE [--probe|--live]" >&2
    exit 2
fi
wifi=$1
unit=$(systemd-escape --template=xax-wifi@.service "$wifi")
trial=session::wifi::interface::split_lab::saved_controllers
runner=$(cargo test --offline --locked --release --bin xax --no-run --message-format=json-render-diagnostics | python3 -c '
import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "xax"]
if len(paths) != 1:
    sys.exit("Could not identify the Xax test executable.")
print(paths[0])')
"$runner" --list --ignored --exact "$trial" | grep -Fxq "$trial: test"
XAX_TEST_SPLIT_WIFI="$wifi" XAX_TEST_SPLIT_LIVE=0 "$runner" --ignored --exact "$trial" --nocapture
[[ $mode == --live ]] || exit 0
if [[ -e /run/xax-sleep ]] || ! systemctl is-active --quiet "$unit"; then
    echo "Need an awake system and an active Xax Wi-Fi service." >&2
    exit 1
fi
echo "Leave both saved controllers powered on. Pairing stays closed."
echo "This briefly interrupts controller input. Sharing the card can also disrupt Wi-Fi."
sudo -v
log=$(mktemp target/wifi-split-XXXXXXXX.log)
echo "Log at $log"
restore_split_service() {
    trap - EXIT
    sudo systemctl start "$unit" || exit 1
    echo "Restored $unit." | tee -a "$log"
}
trap restore_split_service EXIT
trap 'exit 130' INT TERM HUP
sudo systemctl stop "$unit"
sudo env XAX_TEST_SPLIT_WIFI="$wifi" XAX_TEST_SPLIT_LIVE=1 \
    "$runner" --ignored --exact "$trial" --nocapture 2>&1 | tee "$log"
