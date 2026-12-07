#!/usr/bin/env bash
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
files=("$licenses/LICENSE"
    "$trust" "$binary" "$config/modprobe.d/80-xax-adapter.conf" "$unit"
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

# Keep the kernel's driver-name check and firmware replacement together in
# the service. Unbinding in sysfs would lose the previous driver's identity.
recover_takeovers() {
    local path port owner instance tick
    local -n remaining=$1
    local -A retried=()
    for ((tick = 0; ${#remaining[@]} && tick <= 100; tick++)); do
        for path in "${!remaining[@]}"; do
            port=${path##*/}
            owner=$path/$port:1.0/driver
            # The adapter may have been unplugged or the port reused.
            if ! same_adapter "$path" "${remaining[$path]}"; then
                unset 'remaining[$path]'
                continue
            fi
            if [[ $owner -ef /sys/bus/usb/drivers/usbfs ]] &&
                "$binary" status --port "$port" --json | grep -q '"online":true'; then
                unset 'remaining[$path]'
                continue
            fi
            # Retry only a stuck claim, never interrupt a radio initializing
            # under usbfs. All adapters share the same bounded retry window.
            if (( tick >= 30 && tick < 100 )) && [[ ! -v retried[$port] ]] &&
                [[ $owner -ef /sys/bus/usb/drivers/mt76x2u ]]; then
                instance=$(systemd-escape --path --template=xax@.service "$path")
                echo "Retrying Xbox adapter takeover on $port."
                systemctl --no-block restart "$instance"
                retried[$port]=1
            fi
        done
        if (( ${#remaining[@]} && tick < 100 )); then sleep 0.1; fi
    done
    if (( ${#remaining[@]} )); then
        for path in "${!remaining[@]}"; do
            echo "Xbox adapter ${path##*/} did not come online after takeover. Check the Xax service log." >&2
        done
        return 1
    fi
}

refresh_devices() {
    local action=$1 pid paths path wants instance
    local -A adapters=() conflicts=()
    while read -r pid _; do
        [[ $pid == '#' ]] && continue
        paths=$(udevadm trigger --settle --verbose --action=change --subsystem-match=usb \
            --attr-match=idVendor=045e --attr-match="idProduct=$pid")
        [[ $action == start ]] || continue
        # SYSTEMD_WANTS only activates a unit when its device first becomes active.
        while IFS= read -r path; do
            [[ -d $path ]] || continue
            # Older Ubuntu releases lack udevadm info --property and --value.
            wants=$(udevadm info --query=property "$path" | sed -n 's/^SYSTEMD_WANTS=//p') || continue
            [[ " $wants " == *' xax@.service '* ]] || continue
            adapters[$path]=$pid
            if [[ $path/${path##*/}:1.0/driver -ef /sys/bus/usb/drivers/mt76x2u ]]; then
                conflicts[$path]=$pid
            fi
        done <<< "$paths"
    done < firmware.list
    [[ $action == start ]] || return 0

    # A restart can either claim the interface or release it back to mt76x2u.
    # Check both sides of that handoff and verify each affected port once.
    systemctl try-restart 'xax@*.service'
    for path in "${!adapters[@]}"; do
        same_adapter "$path" "${adapters[$path]}" || continue
        instance=$(systemd-escape --path --template=xax@.service "$path")
        systemctl --no-block start "$instance"
        if [[ $path/${path##*/}:1.0/driver -ef /sys/bus/usb/drivers/mt76x2u ]]; then
            conflicts[$path]=${adapters[$path]}
        fi
    done
    if (( ${#conflicts[@]} )); then
        recover_takeovers conflicts
    fi
}

remove_installation() {
    [[ -f $receipt ]] || return 0
    if owns "$rules"; then
        rm -f -- "$rules"
        udevadm control --reload
        refresh_devices remove
    fi
    if owns "$unit"; then
        systemctl stop 'xax@*.service'
    fi
    while IFS= read -r path; do
        rm -f -- "$path"
    done < "$receipt"
    systemctl daemon-reload
    rm -- "$receipt"
    rmdir --ignore-fail-on-non-empty "$state"
    for dir in "$licenses" "${trust%/*}" "$firmware_dir"; do
        if [[ -d $dir ]]; then rmdir --ignore-fail-on-non-empty "$dir"; fi
    done
}

case $mode in
    uninstall) remove_installation; echo 'Xax uninstalled.'; exit 0 ;;
    install|reinstall) stage=${2:?missing staged release} ;;
    *) exit 2 ;;
esac

while read -r pid _ digest _; do
    [[ $pid == '#' ]] && continue
    dest="$firmware_dir/${pid}.bin"
    # An administrator may have provisioned the pinned image before installation.
    if [[ -f $dest ]] && ! owns "$dest" && sha256sum --check --status <<< "$digest  $dest"; then
        continue
    fi
    files+=("$dest")
done < firmware.list
# Publish the activation rule after the binary, service and firmware.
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
    if ! grep -Fqx -- "$path" "$pending"; then rm -f -- "$path"; fi
done < "$receipt"
chmod 0644 "$pending"
mv -fT -- "$pending" "$receipt"
pending=''

systemctl daemon-reload
udevadm control --reload
refresh_devices start
echo 'Xax installed. Dongles will start automatically when connected.'
