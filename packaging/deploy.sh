#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

set -euo pipefail
if (( EUID != 0 )); then
    exec sudo -- "$0" "$@"
fi
umask 022
cd -- "$(dirname -- "$0")"
mode=$1
. ./layout.sh
receipt=$state/installed-files
rules=$config/udev/rules.d/80-xax.rules
unit=$config/systemd/system/xax@.service
supplement=$config/systemd/system/xax-wifi@.service
gamepads=$config/systemd/system/xax-gamepads.service
files=("$licenses/LICENSE"
    "$binary" "$unit" "$supplement" "$gamepads" /etc/xdg/autostart/xax-tray.desktop
    "${unit%/*}/xax-sleep.service" "${unit%/*}/sleep.target.d/80-xax-sleep.conf")

if [[ $ID == steamos ]]; then
    files+=(/etc/atomic-update.conf.d/xax.conf)
fi

exec 9>/run/xax-install.lock
flock 9
systemctl show --property=Version >/dev/null
udevadm control --ping

owns() { [[ -f $receipt ]] && grep -Fqx -- "$1" "$receipt"; }

same_adapter() {
    [[ -r $1/idVendor && $(< "$1/idVendor") == 045e &&
       -r $1/idProduct && $(< "$1/idProduct") == "$2" ]]
}

# Only devices explicitly provisioned for direct USB may leave mt76x2u.
# Check the live session as well as the driver so a failed AP startup is visible.
verify_sessions() {
    local path port pid owner tick driver transport snapshot instance
    local -n remaining=$1
    for ((tick = 0; ${#remaining[@]} && tick <= 100; tick++)); do
        for path in "${!remaining[@]}"; do
            port=${path##*/}
            pid=${remaining[$path]}
            if ! same_adapter "$path" "$pid"; then
                unset 'remaining[$path]'
                continue
            fi
            owner=$path/$port:1.0/driver
            driver=mt76x2u
            transport=wifi
            if [[ -f $stage/usb-$pid.bin ]]; then
                driver=usbfs
                transport=direct_usb
            fi
            [[ $owner -ef /sys/bus/usb/drivers/$driver ]] || continue
            snapshot=$("$binary" status --port "$port" --json) || continue
            if [[ $snapshot == *'"online":true'* && $snapshot == *"\"transport\":\"$transport\""* ]]; then
                unset 'remaining[$path]'
            elif [[ $transport == wifi && $snapshot == *'"radio_blocked":true'* ]]; then
                # The service waits for the owner to clear this particular
                # block. A stopped service cannot recover on its own.
                instance=$(systemd-escape --path --template=xax@.service "$path")
                systemctl is-active --quiet "$instance" || continue
                echo "Xbox adapter $port is waiting for its radio to be enabled." >&2
                "$binary" status --port "$port" >&2
                unset 'remaining[$path]'
            fi
        done
        if (( ${#remaining[@]} && tick < 100 )); then sleep 0.1; fi
    done
    if (( ${#remaining[@]} )); then
        for path in "${!remaining[@]}"; do
            instance=$(systemd-escape --path --template=xax@.service "$path")
            echo "Xbox adapter ${path##*/} did not come online. Check $binary probe and journalctl -b -u '$instance'." >&2
        done
        return 1
    fi
}

refresh_devices() {
    local action=$1 pid paths path wants instance failed=0
    local -A adapters=()
    # Release old USB claims before reprocessing the module-load rule.
    if [[ $action == start ]]; then systemctl stop 'xax@*.service'; fi
    # Also refresh integrated receivers when dropping an earlier direct USB
    # configuration. Only the currently installed rules can request activation.
    for pid in 02e6 02fe 02f9 091e; do
        if ! paths=$(udevadm trigger --settle --verbose --action=change --subsystem-match=usb \
            --attr-match=idVendor=045e --attr-match="idProduct=$pid"); then
            [[ $action == start ]] || return 1
            echo "Could not refresh Xbox receivers for 045e:$pid." >&2
            failed=1
            continue
        fi
        [[ $action == start ]] || continue
        while IFS= read -r path; do
            [[ -d $path ]] || continue
            same_adapter "$path" "$pid" || continue
            if ! wants=$(udevadm info --query=property "$path" | sed -n 's/^SYSTEMD_WANTS=//p') ||
                [[ " $wants " != *' xax@.service '* ]]; then
                same_adapter "$path" "$pid" || continue
                echo "Could not verify udev activation for Xbox adapter ${path##*/}. Check SYSTEMD_WANTS for xax@.service in $rules." >&2
                failed=1
                continue
            fi
            adapters[$path]=$pid
        done <<< "$paths"
    done
    [[ $action == start ]] || return 0
    for path in "${!adapters[@]}"; do
        same_adapter "$path" "${adapters[$path]}" || continue
        instance=$(systemd-escape --path --template=xax@.service "$path")
        systemctl --no-block start "$instance" || failed=1
    done
    verify_sessions adapters || failed=1
    # Refresh an already running card even if a receiver lacked activation.
    systemctl try-restart 'xax-wifi@*.service'
    return "$failed"
}

remove_installation() {
    [[ -f $receipt ]] || return 0
    if owns "$rules"; then
        rm -f -- "$rules"
        udevadm control --reload
        refresh_devices remove
    fi
    if [[ $mode == uninstall ]] && owns "$supplement"; then
        systemctl stop 'xax-wifi@*.service'
        rm -f -- "$state/wifi-dedicated" "$state/wifi-radio"
        local link
        for link in /{etc,run}/systemd/system/multi-user.target.wants/xax-wifi@?*.service; do
            [[ -L $link ]] || continue
            if [[ $link == /run/* ]]; then
                systemctl disable --runtime "${link##*/}"
            else
                systemctl disable "${link##*/}"
            fi
        done
    fi
    if owns "$unit"; then
        systemctl stop 'xax@*.service'
    fi
    if owns "$gamepads"; then
        systemctl stop xax-gamepads.service
    fi
    while IFS= read -r path; do
        rm -f -- "$path"
    done < "$receipt"
    systemctl daemon-reload
    rm -- "$receipt"
    rmdir --ignore-fail-on-non-empty "$state"
    for dir in "$licenses" "$firmware_dir"; do
        if [[ -d $dir ]]; then rmdir --ignore-fail-on-non-empty "$dir"; fi
    done
}

case $mode in
    uninstall) remove_installation; echo 'Xax uninstalled.'; exit 0 ;;
    install|reinstall) stage=${2:?missing staged release} ;;
    *) exit 2 ;;
esac

if [[ -f $stage/80-xax-adapter.conf ]]; then
    files+=("$config/modprobe.d/80-xax-adapter.conf")
    while read -r digest name; do
        [[ -f $stage/usb-$name ]] || continue
        sha256sum --check --status <<< "$digest  $stage/usb-$name" ||
            { echo "Invalid staged USB image for $name" >&2; exit 1; }
        files+=("$state/usb-$name")
    done < usb.sha256
fi
# Publish activation only after the binary and policy.
files+=("$rules")

for dest in "${files[@]}"; do
    if [[ ! -s "$stage/${dest##*/}" || ! -f "$stage/${dest##*/}" ]]; then
        echo "Missing or empty staged file for $dest. Run ./install.sh again." >&2
        exit 1
    fi
    if [[ -e $dest || -L $dest ]] && ! owns "$dest"; then
        echo "Installation would overwrite an unmanaged file at $dest" >&2
        exit 1
    fi
done

# Older direct sessions rebind mt76x2u on exit, while the incompatible
# Xbox image is still resident. Stop before replacing files or units. A
# physical disconnect is needed for a clean change to the stock driver.
for path in /sys/bus/usb/devices/*-*; do
    [[ -r $path/idProduct ]] || continue
    pid=$(< "$path/idProduct")
    [[ $pid == 02e6 || $pid == 02fe || $pid == 02f9 || $pid == 091e ]] || continue
    same_adapter "$path" "$pid" || continue
    if [[ ! -f $stage/usb-$pid.bin && $path/${path##*/}:1.0/driver -ef /sys/bus/usb/drivers/usbfs ]]; then
        echo "Unplug Xbox adapter ${path##*/} before switching from direct USB to mt76x2u. Run the installer again, then reconnect it." >&2
        exit 1
    fi
done

if [[ $mode == reinstall ]]; then
    remove_installation
fi
install -d -m 0755 "$state"
touch "$receipt"
pending=''
trap 'if [[ -n $pending ]]; then rm -f -- "$pending"; fi' EXIT
for dest in "${files[@]}"; do
    dir=${dest%/*}
    mkdir -p -- "$dir"
    pending=$(mktemp --tmpdir="$dir" .xax-XXXXXXXX)
    perm=0644
    if [[ $dest == "$binary" ]]; then perm=0755; fi
    install -m "$perm" -- "$stage/${dest##*/}" "$pending"
    # Record ownership first so an interrupted installation is always removable.
    if ! owns "$dest"; then printf '%s\n' "$dest" >> "$receipt"; fi
    mv -fT -- "$pending" "$dest"
    pending=''
done

# Retire files dropped from this release. Keep the old receipt until cleanup
# succeeds so another install or uninstall can finish an interrupted update.
pending=$(mktemp --tmpdir="$state" .installed-files-XXXXXXXX)
printf '%s\n' "${files[@]}" > "$pending"
while IFS= read -r path; do
    if grep -Fqx -- "$path" "$pending"; then continue; fi
    # A previous installation may be the owner's only local copy. Keep
    # managed images through an upgrade without selecting them for use.
    case $path in
        "$firmware_dir"/????.bin|"$state"/usb-????.bin)
            if [[ -f $path ]]; then printf '%s\n' "$path" >> "$pending"; fi ;;
        *) rm -f -- "$path" ;;
    esac
done < "$receipt"
chmod 0644 "$pending"
mv -fT -- "$pending" "$receipt"
pending=''

# Add the device activation link to existing selections without starting a
# stopped service. Retain runtime-only enablement and the selected radio.
for link in /{etc,run}/systemd/system/multi-user.target.wants/xax-wifi@?*.service; do
    [[ -L $link ]] || continue
    instance=${link##*/}
    name=$(systemd-escape --unescape --template=xax-wifi@.service "$instance")
    [[ $name =~ ^[a-zA-Z0-9_.][a-zA-Z0-9_.-]{0,14}$ && $name != . && $name != .. ]] || continue
    if [[ ! -e $state/wifi-radio ]]; then
        address=/sys/class/net/$name/phy80211/macaddress
        if [[ -r $address ]]; then
            pending=$(mktemp --tmpdir="$state" .wifi-radio-XXXXXXXX)
            printf '%s %s\n' "$name" "$(< "$address")" > "$pending"
            mv -fT -- "$pending" "$state/wifi-radio"
            pending=''
        else
            echo "Reconnect $name and run sudo xax wifi on $name to confirm its identity." >&2
        fi
    fi
    scope=()
    if [[ $link == /run/* ]]; then scope=(--runtime); fi
    # The .device unit exists at runtime only. Some systemctl versions
    # warn while printing successful link changes. Errors still propagate.
    systemctl --no-reload "${scope[@]}" enable --quiet "$instance"
done
systemctl daemon-reload
udevadm control --reload
systemctl try-restart xax-gamepads.service
refresh_devices start
echo 'Xax installed. Dongles will start automatically when connected.'
