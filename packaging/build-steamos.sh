#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Stream only the build inputs into a disposable container. No host mounts,
# package changes or privileged container are needed.
set -euo pipefail
cd -- "$(dirname -- "$0")/.."
required=$(sed -nE 's/^rust-version[[:space:]]*=[[:space:]]*"([0-9.]+)".*/\1/p' Cargo.toml)
[[ -n $required ]] || { echo 'Missing Rust version in Cargo.toml.' >&2; exit 1; }
if ! command -v podman >/dev/null; then
    echo 'SteamOS builds need Podman. Update SteamOS and run ./install.sh in Desktop Mode.' >&2
    exit 1
fi

echo "Building Xax with Rust $required in Podman." >&2
revision=
if [[ -e .git ]]; then revision=$(git rev-parse --short=12 HEAD 2>/dev/null || true); fi
find src -type f -name '*.rs' -print0 |
    tar -cf - Cargo.toml Cargo.lock build.rs firmware/wake/mt76x2/ram.{text,constants} packaging/usb.sha256 --null -T - |
    podman run --rm -i --env "XAX_REVISION=$revision" "docker.io/library/rust:$required-bookworm" bash -euc '
        mkdir /build
        cd /build
        tar -xf -
        # Keep the executable independent of the SteamOS OpenSSL version.
        export OPENSSL_STATIC=1 OPENSSL_LIB_DIR=$(pkg-config --variable=libdir openssl)
        export OPENSSL_INCLUDE_DIR=/usr/include
        cargo build --release --locked >&2
        cat target/release/xax
    ' > "$1"
chmod 0755 "$1"
"$1" --help >/dev/null
