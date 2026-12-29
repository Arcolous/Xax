#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Build unprivileged. Run only the explicitly selected hardware test as root.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
if [[ $# != 1 || ! ( $1 == --check || $1 =~ ^[[:alnum:]_][[:alnum:]_.-]{0,14}$ ) ]]; then
    echo "Usage: bash tests/wifi-isolate.sh --check|WIFI_INTERFACE" >&2
    exit 2
fi
runner=$(cargo test --locked --offline --no-run --bin xax --message-format=json-render-diagnostics | python3 -c '
import json, sys
paths = [m["executable"] for m in map(json.loads, sys.stdin)
         if m.get("executable") and m["profile"]["test"] and m["target"]["name"] == "xax"]
if len(paths) != 1:
    sys.exit("Could not identify the Xax test executable.")
print(paths[0])')
lab=session::wifi::interface::isolation::shared_radio_roles
"$runner" --list --ignored --exact "$lab" | grep -Fx "$lab: test" >/dev/null
if [[ $1 == --check ]]; then
    exec "$runner" session::wifi::hardware:: session::wifi::interface:: session::wifi::roam:: session::wifi::nm::
fi
if [[ ! -d /sys/class/net/$1/phy80211 ]]; then
    echo "Expected a Wi-Fi station" >&2
    exit 2
fi
echo 'This may stall Wi-Fi even after the test ends. Keep independent access available.'
echo 'Keep controllers off. Ctrl-C stops the test and releases temporary settings.'
exec sudo env XAX_ISOLATE_WIFI="$1" "$runner" --ignored --exact "$lab" --nocapture
