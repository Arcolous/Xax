#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Run the desktop bridge against a private graph with no hardware monitors.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
runtime=$(mktemp -d)
pids=()
cleanup() {
    local result=$?
    if (( ${#pids[@]} )); then
        kill "${pids[@]}" 2>/dev/null || true
        wait || true
    fi
    if (( result )); then cat "$runtime"/*.log >&2; fi
    rm -rf -- "$runtime"
}
trap cleanup EXIT
export XDG_RUNTIME_DIR="$runtime" PIPEWIRE_RUNTIME_DIR="$runtime" PIPEWIRE_REMOTE=pipewire-0
export XDG_STATE_HOME="$runtime/state" XDG_CONFIG_HOME="$runtime/config" XDG_CACHE_HOME="$runtime/cache"
export DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus"
unset XAX_AUDIO_UID SUDO_UID
dbus-daemon --session --nofork --address="$DBUS_SESSION_BUS_ADDRESS" >"$runtime/bus.log" 2>&1 &
pids+=("$!")
pipewire >"$runtime/pipewire.log" 2>&1 &
pids+=("$!")
for ((i=0; i<100; i++)); do
    [[ -S $runtime/pipewire-0 && -S $runtime/bus ]] && break
    sleep 0.05
done
[[ -S $runtime/pipewire-0 && -S $runtime/bus ]]
wireplumber --profile=policy >"$runtime/wireplumber.log" 2>&1 &
pids+=("$!")
cargo test --locked linux_headset_ -- --ignored
