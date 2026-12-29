#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

set -euo pipefail

usage() {
    echo 'Usage: ./install.sh [--reinstall] [--skip-deps] [--no-native-wake] [--usb-firmware FILE]...'
    echo '  --reinstall           Remove the previous installation after building.'
    echo '  --skip-deps           Skip system package installation.'
    echo '  --no-native-wake      Disable native controller wake during suspend.'
    echo '  --usb-firmware FILE   Use direct USB for the model matching this local image.'
}
mode=install
install_deps=yes
native_wake=yes
images=()
while (( $# )); do
    case $1 in
        --reinstall) mode=reinstall ;;
        --skip-deps) install_deps=no ;;
        --no-native-wake) native_wake=no ;;
        --usb-firmware)
            if [[ $# -lt 2 || ! -f $2 ]]; then
                echo 'Expected --usb-firmware FILE with a local image.' >&2
                exit 2
            fi
            images+=("$(realpath -- "$2")")
            shift ;;
        --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
    shift
done

cd -- "$(dirname -- "$0")"
. packaging/layout.sh
stage=$(realpath -- "$(mktemp -d)")
trap 'rm -rf -- "$stage"' EXIT

# Select the model by the pinned bytes, never by the supplied filename.
direct=()
for image in "${images[@]}"; do
    cp -- "$image" "$stage/image"
    read -r digest _ < <(sha256sum < "$stage/image")
    name=
    while read -r checksum file; do
        [[ $checksum == "$digest" ]] || continue
        if [[ -n $name ]]; then
            echo "Ambiguous USB firmware checksum in packaging/usb.sha256: $digest" >&2
            exit 1
        fi
        name=$file
    done < packaging/usb.sha256
    if [[ ! $name =~ ^[0-9a-f]{4}\.bin$ || -e $stage/usb-$name ]]; then
        echo "Unrecognized or duplicate USB firmware: $image" >&2
        exit 1
    fi
    mv "$stage/image" "$stage/usb-$name"
    direct+=("${name%.bin}")
done

if [[ $install_deps == yes ]]; then
    bash packaging/install-dependencies.sh
fi
if [[ $ID == steamos ]]; then
    if (( EUID != 0 )); then
        echo 'SteamOS needs sudo for deployment. If you have no password, run passwd first.'
        sudo -v
    fi
    bash packaging/build-steamos.sh "$stage/xax"
else
    bash packaging/build-release.sh "$stage/xax"
fi
install -m 0644 packaging/{xax@.service,xax-wifi@.service,xax-gamepads.service,xax-sleep.service,80-xax-sleep.conf,xax-tray.desktop} "$stage/"

if [[ $ID == steamos ]]; then
    install -m 0644 packaging/xax.conf "$stage/"
    sed -i "s|/usr/local/bin/xax|$binary|g" "$stage"/xax*.service "$stage/xax-tray.desktop"
fi
if [[ $native_wake == no ]]; then
    sed -i '/^ExecStart=/s/$/ --no-native-wake/' "$stage/xax@.service"
fi
if (( ${#direct[@]} )); then
    sed -i "/^ExecStart=/s/$/ --direct-usb ${direct[*]}/" "$stage/xax@.service"
    for pid in "${direct[@]}"; do
        # Suppress automatic module loading only for the selected models.
        echo "alias usb:v045Ep${pid^^}* off" >> "$stage/80-xax-adapter.conf"
        cat >> "$stage/80-xax.rules" <<RULES
ACTION=="add", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_interface", ENV{MODALIAS}=="usb:v045Ep${pid^^}*", RUN{builtin}="kmod load uinput uhid"
ACTION!="remove", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ATTR{idVendor}=="045e", ATTR{idProduct}=="$pid", ENV{.XAX_TRANSPORT}="direct_usb"
RULES
    done
    cat >> "$stage/80-xax.rules" <<'RULES'
ACTION=="add|change", ENV{.XAX_TRANSPORT}=="direct_usb", RUN{builtin}+="kmod load uinput uhid"
ACTION=="add|change", ENV{.XAX_TRANSPORT}=="direct_usb", ATTR{power/wakeup}=="disabled", ATTR{power/wakeup}="enabled"
RULES
fi
cat packaging/80-xax.rules >> "$stage/80-xax.rules"
install -m 0644 LICENSE "$stage/"
packaging/deploy.sh "$mode" "$stage"

# XDG autostart covers future logins. Start this desktop's instance as the
# invoking user only, respecting the same per-user preference as at login.
if (( EUID != 0 )) && [[ -n ${DBUS_SESSION_BUS_ADDRESS:-} && -n ${WAYLAND_DISPLAY:-}${DISPLAY:-} ]]; then
    "$binary" tray </dev/null >/dev/null 2>&1 &
fi
