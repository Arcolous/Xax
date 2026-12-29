#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

set -euo pipefail

cd -- "$(dirname -- "$0")/.."
required=$(sed -nE 's/^rust-version[[:space:]]*=[[:space:]]*"([0-9]+\.[0-9]+\.[0-9]+)".*/\1/p' Cargo.toml)
if [[ -z $required ]]; then
    echo 'Cannot read the required Rust version from Cargo.toml.' >&2
    exit 1
fi

meets_minimum() {
    local output version
    output=$("$1" --version 2>/dev/null) || return 1
    read -r _ version _ <<< "$output"
    [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] &&
        sort -VC <<< "$required"$'\n'"$version"
}

build_release() {
    local host
    local build=(build --release --locked --target-dir target)
    if (( $# == 0 )); then
        exec cargo "${build[@]}"
    fi
    # An explicit host target overrides both build.target and CARGO_BUILD_TARGET.
    # Stage only the executable produced by this build, even in an old checkout.
    host=$("${RUSTC:-rustc}" -vV | sed -n 's/^host: //p')
    [[ -n $host ]] || { echo 'Cannot determine the Rust host target.' >&2; exit 1; }
    cargo "${build[@]}" --target "$host"
    install -m 0755 "target/$host/release/xax" "$1"
}
if meets_minimum "${RUSTC:-rustc}" && meets_minimum cargo; then
    build_release "$@"
    exit 0
fi

echo "Using Rust $required to build Xax." >&2
rustup=$(command -v rustup || true)
rustup=${rustup:-${CARGO_HOME:-$HOME/.cargo}/bin/rustup}
if [[ ! -x $rustup ]]; then
    cache=${XDG_CACHE_HOME:-$HOME/.cache}/xax/rust
    rustup=$cache/bin/rustup
    export RUSTUP_HOME=$cache/rustup
    if [[ ! -x $rustup ]]; then
        bootstrap=$(mktemp)
        trap 'rm -f -- "$bootstrap"' EXIT
        curl --fail --show-error --silent --location --proto '=https' --tlsv1.2 \
            https://sh.rustup.rs -o "$bootstrap"
        CARGO_HOME="$cache" sh "$bootstrap" -y --no-modify-path --default-toolchain none
        rm -f -- "$bootstrap"
        trap - EXIT
    fi
fi

if ! compiler=$("$rustup" which --toolchain "$required" rustc 2>/dev/null); then
    "$rustup" toolchain install "$required" --profile minimal
    compiler=$("$rustup" which --toolchain "$required" rustc)
fi
# Use the matching Cargo and compiler even when distro binaries come first on PATH.
export RUSTC="$compiler"
export PATH="${compiler%/*}:$PATH"
build_release "$@"
