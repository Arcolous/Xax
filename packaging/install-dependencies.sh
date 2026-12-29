#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Only the package manager needs root. Keep Rustup and Cargo in the user's account.
set -euo pipefail

. "$(dirname -- "$0")/layout.sh"

case ${ID:-} in
    fedora)
        packages=(gcc glibc-devel pkgconf-pkg-config openssl-devel ca-certificates
                  mt7xxx-firmware pipewire-utils libnotify polkit util-linux-core systemd systemd-udev)
        # Fedora's curl-minimal also supports the HTTPS downloads we use.
        command -v curl >/dev/null || packages+=(curl)
        installed() { rpm -q --quiet "$1"; }
        ;;
    ubuntu)
        packages=(build-essential pkg-config libssl-dev ca-certificates curl
                  pipewire-bin libnotify-bin util-linux systemd udev)
        command -v pkexec >/dev/null || packages+=(pkexec)
        # Ubuntu split the MediaTek firmware into its own package in 26.04.
        release=${VERSION_ID:-0}
        if (( ${release%%.*} >= 26 )); then
            packages+=(linux-firmware-mediatek)
        else
            packages+=(linux-firmware)
        fi
        installed() {
            [[ $(dpkg-query -W -f='${db:Status-Status}' "$1" 2>/dev/null) == installed ]]
        }
        ;;
    *) exit 0 ;;
esac

missing=()
for pkg in "${packages[@]}"; do
    installed "$pkg" || missing+=("$pkg")
done
(( ${#missing[@]} )) || exit 0

echo "Installing missing Xax dependencies: ${missing[*]}"
as_root=()
if (( EUID != 0 )); then
    as_root=(sudo --)
fi
case $ID in
    fedora)
        "${as_root[@]}" dnf install -y "${missing[@]}"
        ;;
    ubuntu)
        "${as_root[@]}" apt-get update
        "${as_root[@]}" apt-get install -y --no-remove "${missing[@]}"
        ;;
esac
