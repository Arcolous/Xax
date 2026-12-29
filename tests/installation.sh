#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Run the public scripts against a disposable system tree, without USB or root.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
bwrap --unshare-user --uid 0 --gid 0 --unshare-pid --die-with-parent \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp \
    --tmpfs /sys --tmpfs /usr/local --tmpfs /usr/lib/firmware --tmpfs /var/lib \
    --tmpfs /etc --tmpfs /usr/lib/udev/rules.d \
    --ro-bind "$repo" /tmp/src --chdir /tmp -- bash -euo pipefail <<'TEST'
mkdir -p checkout/bin /sys/devices/hub/{2-1,2-2} /usr/local/bin
cd checkout
cp /tmp/src/{install.sh,uninstall.sh,Cargo.toml,build.rs,LICENSE} .
cp -r /tmp/src/packaging .
echo ID=fedora > /etc/os-release
trust=/usr/local/share/xax/xax-trust.pem
licenses=/usr/local/share/licenses/xax
real_udev=$(command -v udevadm || true)
export PATH="$PWD/bin:$PATH"
# Never call a real package manager in the disposable system.
for tool in apt-get dnf; do
    printf '#!/bin/sh\nexit 99\n' > "bin/$tool"
done
# Ubuntu's awk symlink goes through /etc/alternatives, hidden by the empty
# /etc above. Exercise the same constraint on hosts with a standalone awk.
printf '#!/bin/sh\necho "Installer unexpectedly called awk" >&2\nexit 127\n' > bin/awk
printf '#!/bin/sh\necho installed\n' > bin/dpkg-query
printf '#!/bin/sh\nexit 0\n' > bin/rpm
cat > bin/rustc <<'EOF'
#!/bin/sh
if [ "$1" = -vV ]; then echo 'host: test-linux'; exit 0; fi
echo 'rustc 999.0.0'
EOF
cat > bin/cargo <<'EOF'
#!/bin/sh
if [ "$1" = --version ]; then echo 'cargo 999.0.0'; exit 0; fi
case "$*" in
    *" --target test-linux") target=test-linux ;;
    *) target=$CARGO_BUILD_TARGET ;;
esac
mkdir -p "target/$target/release"
cp build-input "target/$target/release/xax"
EOF
cat > bin/systemctl <<'EOF'
#!/bin/sh
echo "$*" >> /tmp/systemctl-log
if [ "$1" = is-active ] && [ -f /tmp/inactive ]; then exit 3; fi
if [ "$1" = --no-block ] && [ "$3" = "${XAX_FAIL_INSTANCE:-}" ]; then exit 1; fi
EOF
cat > bin/rmmod <<'EOF'
#!/bin/sh
echo "$0 $*" >> /tmp/module-log
exit 1
EOF
ln -s rmmod bin/modprobe
cat > bin/udevadm <<'EOF'
#!/bin/bash
if [ "$1" = trigger ] && [ -f /tmp/plugged ]; then
    [[ " $* " == *" --subsystem-match=usb --attr-match=idVendor=045e "* ]] || exit 1
    case "${!#}" in
        --attr-match=idProduct=02e6) echo /sys/devices/hub/2-1 ;;
        --attr-match=idProduct=02fe)
            [[ ! -e /tmp/trigger-failure ]] || exit 1
            echo /sys/devices/hub/2-2 ;;
    esac
elif [ "$1" = info ]; then
    if [[ ${!#} == /sys/devices/hub/2-2 ]]; then
        if [[ -e /tmp/unplug ]]; then
            rm "${!#}/idProduct"
            exit 1
        fi
        [[ ! -e /tmp/unreadable-properties ]] || exit 1
        if [[ -e /tmp/missing-wants ]]; then echo 'SYSTEMD_WANTS=other.service'; exit 0; fi
    fi
    echo 'OTHER_PROPERTY=1'
    echo 'SYSTEMD_WANTS=other.service xax@.service'
fi
EOF
cat > bin/curl <<'EOF'
#!/bin/bash
echo "$*" >> /tmp/network-log
exit 99
EOF
chmod +x bin/*

printf 'local original image\n' > member.bin
printf 'local slim image\n' > slim.bin
printf 'local integrated image\n' > integrated.bin
for pair in member:02e6 slim:02fe integrated:091e; do
    read -r digest _ < <(sha256sum "${pair%:*}.bin")
    printf '%s  %s.bin\n' "$digest" "${pair#*:}"
done > packaging/usb.sha256
state=/var/lib/xax
alias_file=/usr/local/lib/modprobe.d/80-xax-adapter.conf
shared=/usr/lib/firmware/other-driver.bin
managed=/usr/lib/firmware/xax/02fe.bin
rule=/usr/local/lib/udev/rules.d/80-xax.rules
unit=/usr/local/lib/systemd/system/xax@.service
tray=/etc/xdg/autostart/xax-tray.desktop
printf 'pre-existing firmware\n' > "$shared"
mkdir -p /usr/lib/firmware/xax
cp member.bin /usr/lib/firmware/xax/02e6.bin
printf '#!/bin/sh\necho one\n' > build-input
# A configured default target must never cause an old host binary to be installed.
export CARGO_BUILD_TARGET=other-linux
mkdir -p target/release
printf '#!/bin/sh\necho stale\n' > target/release/xax
./install.sh --no-native-wake > /tmp/opt-out.log
grep -Fxq 'ExecStart=/usr/local/bin/xax serve %f --no-native-wake' "$unit"
./install.sh > /tmp/default.log
cmp /tmp/opt-out.log /tmp/default.log
cmp packaging/xax@.service "$unit"
cmp packaging/xax-tray.desktop "$tray"
grep -Fxq 'Exec=/usr/local/bin/xax tray' "$tray"
grep -Fxq "$tray" "$state/installed-files"
grep -Fxq 'Restart=on-failure' "$unit"
grep -Fxq 'RestartPreventExitStatus=69' "$unit"
[[ $(/usr/local/bin/xax) == one ]]
[[ ! -e /tmp/module-log ]]
[[ ! -e $trust ]]
cmp LICENSE "$licenses/LICENSE"
# Simulate the old installer's managed external certificate file.
mkdir -p "${trust%/*}"
echo damaged > "$trust"
echo "$trust" >> "$state/installed-files"
echo damaged > "$licenses/LICENSE"
[[ ! -e $managed && ! -e $alias_file && ! -e /tmp/network-log ]]
[[ ! -f $state/usb-02e6.bin ]]
cmp member.bin /usr/lib/firmware/xax/02e6.bin
if grep -q '^--no-block start ' /tmp/systemctl-log; then exit 1; fi

# An incomplete release must leave the old install alone.
: > /tmp/systemctl-log
mv LICENSE saved-license
if ./install.sh --reinstall 2>/tmp/missing-license.log; then exit 1; fi
grep -Fq 'LICENSE' /tmp/missing-license.log
[[ $(/usr/local/bin/xax) == one && -f $rule && -f $trust ]]
if grep -Fxq 'stop xax@*.service' /tmp/systemctl-log; then exit 1; fi
mv saved-license LICENSE
[[ ! -e /tmp/network-log ]]

# Migrate an old managed alias and image. A local image must not opt in.
touch /tmp/plugged
slim=/sys/devices/hub/2-2/2-2:1.0
original=/sys/devices/hub/2-1/2-1:1.0
echo 045e > "${original%/*}/idVendor"
echo 02e6 > "${original%/*}/idProduct"
echo 045e > "${slim%/*}/idVendor"
echo 02fe > "${slim%/*}/idProduct"
driver=/sys/bus/usb/drivers/mt76x2u
mkdir -p "$driver" "$original" "$slim" /sys/bus/usb/drivers/usbfs
ln -s "$driver" "$original/driver"
ln -s "$driver" "$slim/driver"
mkdir -p /sys/bus/usb/devices
ln -s "${original%/*}" /sys/bus/usb/devices/2-1
ln -s "${slim%/*}" /sys/bus/usb/devices/2-2
mkdir -p "${alias_file%/*}"
echo obsolete > "$alias_file"
cp slim.bin "$managed"
printf '%s\n' "$alias_file" "$managed" >> "$state/installed-files"
cat > build-input <<'EOF'
#!/bin/sh
if [ "$1" = status ]; then
    if [ -f /tmp/blocked ] && [ "$3" = 2-1 ]; then
        if [ "$4" = --json ]; then
            echo '{"adapters":[{"online":false,"radio_blocked":true,"error":"software blocked"}]}'
        else
            echo 'wlan42 is software blocked. To enable this receiver, run sudo rfkill unblock 90'
        fi
        exit 0
    fi
    test "$2" = --port && test "$4" = --json || exit 1
    echo "$3" >> /tmp/status-ports
    if [ -f /tmp/offline ]; then
        echo '{"adapters":[{"online":false}]}'
    else
        transport=wifi
        if [ -f /tmp/direct ] && [ "$3" = 2-1 ]; then transport=direct_usb; fi
        printf '{"adapters":[{"online":true,"transport":"%s"}]}\n' "$transport"
    fi
else
    echo two
fi
EOF
for file in packaging/{xax@.service,80-xax.rules}; do
    echo '# second release' >> "$file"
done

obsolete=/usr/local/lib/modprobe.d/old-xax-test.conf
touch "$obsolete"
echo "$obsolete" >> /var/lib/xax/installed-files
./install.sh
[[ $(/usr/local/bin/xax) == two ]]
[[ ! -e /tmp/module-log ]]
[[ ! -e $obsolete ]]
[[ ! -e $trust ]]
cmp LICENSE "$licenses/LICENSE"
[[ ! -e $alias_file ]]
cmp packaging/80-xax.rules "$rule"
# A USB bind follows add. Losing the current systemd tag at that point
# immediately stops the service through BindsTo, even on a present device.
check_activation() (
    [[ -n $real_udev ]] || return 0
    export SYSTEMD_DEVICE_VERIFY_SYSFS=0
    dev=/sys/devices/activation/1-2
    mkdir -p "$dev"
    ln -sfn /sys/bus/usb "$dev/subsystem"
    echo DEVTYPE=usb_device > "$dev/uevent"
    for model in 045e:02e6 045e:02fe 045e:091e 045e:02f9 0e8d:02e6; do
        echo "${model%:*}" > "$dev/idVendor"
        echo "${model#*:}" > "$dev/idProduct"
        for action in add change bind unbind; do
            properties=$("$real_udev" test --action="$action" "$dev" 2>/tmp/udev-log)
            if [[ " $* " == *" $model "* ]]; then
                grep -Eq '^[[:space:]]*SYSTEMD_WANTS=xax@\.service$' <<< "$properties" &&
                    grep -Eq '^[[:space:]]*CURRENT_TAGS=.*:systemd:' <<< "$properties" ||
                    { echo "Lost Xax activation on $model $action" >&2; echo "$properties" >&2; exit 1; }
            elif grep -q 'xax@.service' <<< "$properties"; then exit 1; fi
        done
    done
)
check_activation 045e:02e6 045e:02fe 045e:02f9 045e:091e
# Exercise the actual udev rules on a synthetic, blocked USB radio. Neither
# the kernel block nor an unrelated radio's Wi-Fi classification may change.
if [[ -n $real_udev ]]; then
    (
        export SYSTEMD_DEVICE_VERIFY_SYSFS=0
        dev=/sys/devices/test-usb/1-1
        phy=$dev/1-1:1.0/ieee80211/phy9
        switch=$phy/rfkill99
        ap=$dev/1-1:1.0/net/xax9ap
        mkdir -p "$switch" "$ap" /sys/class/{ieee80211,rfkill,net}
        touch "$dev/uevent" "$dev/1-1:1.0/uevent" "$phy/uevent"
        ln -s /sys/bus/usb "$dev/subsystem"
        ln -s /sys/bus/usb "$dev/1-1:1.0/subsystem"
        ln -s /sys/class/ieee80211 "$phy/subsystem"
        ln -s /sys/class/rfkill "$switch/subsystem"
        ln -s /sys/class/net "$ap/subsystem"
        printf 'INTERFACE=xax9ap\nIFINDEX=99\n' > "$ap/uevent"
        echo wlan > "$switch/type"
        echo 1 > "$switch/soft"
        printf 'RFKILL_NAME=phy9\nRFKILL_TYPE=wlan\nRFKILL_STATE=0\n' > "$switch/uevent"
        for radio in 045e:02e6:xbox-wireless 045e:02fe:xbox-wireless 045e:02f9:xbox-wireless 045e:091e:xbox-wireless 045e:1234:wlan 0e8d:02e6:wlan; do
            IFS=: read -r vendor product expected <<< "$radio"
            echo "$vendor" > "$dev/idVendor"
            echo "$product" > "$dev/idProduct"
            for action in add change; do
                properties=$("$real_udev" test --action="$action" "$switch" 2>/tmp/udev-log)
                grep -Eq "^[[:space:]]*RFKILL_TYPE=$expected$" <<< "$properties"
                grep -Eq '^[[:space:]]*RFKILL_STATE=0$' <<< "$properties"
                [[ $(< "$switch/soft") == 1 ]]
                properties=$("$real_udev" test --action="$action" "$ap" 2>/tmp/udev-log)
                if [[ $expected == xbox-wireless ]]; then
                    grep -Eq '^[[:space:]]*NM_UNMANAGED=1$' <<< "$properties"
                elif grep -q 'NM_UNMANAGED=' <<< "$properties"; then exit 1; fi
            done
        done

        # On a computer radio only Xax's AP is reserved at device creation.
        # A digit followed by a wildcard alone would also match xax2labap.
        for spec in xax0ap:wlan xax23ap:wlan wlp9s0:wlan xax23rx:wlan xax23ap:ether \
                    xaxap:wlan xax2labap:wlan xax09ap:wlan xax23ap0:wlan; do
            name=${spec%:*}
            iface=/sys/devices/test-pci/net/$name
            mkdir -p "$iface"
            ln -sfn /sys/class/net "$iface/subsystem"
            printf 'INTERFACE=%s\nIFINDEX=100\nDEVTYPE=%s\n' "$name" "${spec#*:}" > "$iface/uevent"
            for action in add change; do
                properties=$("$real_udev" test --action="$action" "$iface" 2>/tmp/udev-log)
                if [[ $spec == xax0ap:wlan || $spec == xax23ap:wlan ]]; then
                    grep -Eq '^[[:space:]]*NM_UNMANAGED=1$' <<< "$properties"
                elif grep -q 'NM_UNMANAGED=' <<< "$properties"; then exit 1; fi
            done
        done
    )
fi
cmp packaging/xax@.service "$unit"
supplement=${unit%/*}/xax-wifi@.service
cmp packaging/xax-wifi@.service "$supplement"
gamepads=${unit%/*}/xax-gamepads.service
cmp packaging/xax-gamepads.service "$gamepads"
for service in "$unit" "$supplement"; do
    grep -Fxq 'Wants=xax-gamepads.service' "$service"
    grep -Eq '^After=.*xax-gamepads\.service' "$service"
done
grep -Fxq 'Restart=on-failure' "$supplement"
grep -Fxq 'RestartPreventExitStatus=69' "$supplement"
grep -Fxq 'RuntimeDirectory=xax-wifi-%I' "$supplement"
grep -Fxq 'RuntimeDirectoryMode=0700' "$supplement"
grep -Fxq 'RuntimeDirectoryPreserve=yes' "$supplement"
grep -Fxq 'ConditionPathExists=!/run/xax-wifi-%I/stalled' "$supplement"
grep -Fxq 'WantedBy=multi-user.target sys-subsystem-net-devices-%i.device' "$supplement"
grep -Fxq 'KillMode=mixed' "$supplement"
grep -Fxq 'ExecStopPost=/usr/local/bin/xax wifi restore %I' "$supplement"
grep -Fxq 'try-restart xax-gamepads.service' /tmp/systemctl-log
if grep -Eq '^(enable|start) xax-wifi@' /tmp/systemctl-log; then exit 1; fi
sleep_unit=${unit%/*}/xax-sleep.service
sleep_wants=${unit%/*}/sleep.target.d/80-xax-sleep.conf
cmp packaging/xax-sleep.service "$sleep_unit"
cmp packaging/80-xax-sleep.conf "$sleep_wants"
cmp slim.bin "$managed"
grep -Fxq 'stop xax@*.service' /tmp/systemctl-log
for device in /sys/devices/hub/*; do
    instance=$(systemd-escape --path --template=xax@.service "$device")
    grep -Fxq -- "--no-block start $instance" /tmp/systemctl-log
done

# Never unload the shared kernel module, change another card, or detach a
# dongle from the kernel just because a local file is present.
wifi=/sys/devices/hub/2-3/2-3:1.0
mkdir -p "$wifi"
ln -s "$driver" "$wifi/driver"
touch "$driver/unbind"
[[ $(sort /tmp/status-ports) == $'2-1\n2-2' ]]
printf '#!/bin/sh\ntest "$1" = 0.1\n' > bin/sleep
chmod +x bin/sleep

# A present, supported adapter cannot silently disappear from verification.
for fault in missing-wants unreadable-properties trigger-failure unplug; do
    touch "/tmp/$fault"
    : > /tmp/systemctl-log
    : > /tmp/status-ports
    if [[ $fault == unplug ]]; then
        ./install.sh >/tmp/install-log 2>/tmp/start-log
        echo 02fe > "${slim%/*}/idProduct"
    else
        if ./install.sh >/tmp/install-log 2>/tmp/start-log; then exit 1; fi
        if [[ $fault == trigger-failure ]]; then
            grep -Fq 'Could not refresh Xbox receivers for 045e:02fe' /tmp/start-log
        else
            grep -Fq 'Could not verify udev activation for Xbox adapter 2-2' /tmp/start-log
        fi
        if grep -q 'Xax installed' /tmp/install-log; then exit 1; fi
    fi
    instance=$(systemd-escape --path --template=xax@.service "${original%/*}")
    [[ $(grep '^--no-block start ' /tmp/systemctl-log) == "--no-block start $instance" ]]
    [[ $(cat /tmp/status-ports) == 2-1 ]]
    [[ $(grep -Fxc 'try-restart xax-wifi@*.service' /tmp/systemctl-log) == 1 ]]
    rm "/tmp/$fault"
done

# A rejected start must not strand the other receiver or the running card.
: > /tmp/systemctl-log
instance=$(systemd-escape --path --template=xax@.service "${slim%/*}")
if XAX_FAIL_INSTANCE="$instance" ./install.sh >/tmp/install-log 2>/tmp/start-log; then exit 1; fi
[[ $(grep -c '^--no-block start ' /tmp/systemctl-log) == 2 ]]
[[ $(grep -Fxc 'try-restart xax-wifi@*.service' /tmp/systemctl-log) == 1 ]]

# A bound module alone is insufficient. Both sessions must be reachable.
: > /tmp/systemctl-log
touch /tmp/offline
if ./install.sh >/tmp/install-log 2>/tmp/start-log; then exit 1; fi
grep -q 'Xbox adapter 2-2 did not come online' /tmp/start-log
grep -q 'Xbox adapter 2-1 did not come online' /tmp/start-log
grep -Fq 'Check /usr/local/bin/xax probe' /tmp/start-log
[[ $(grep -Fxc 'try-restart xax-wifi@*.service' /tmp/systemctl-log) == 1 ]]
if grep -q 'Xax installed' /tmp/install-log; then exit 1; fi
rm /tmp/offline

# A service waiting for this receiver's switch is installed but offline.
# The same block must never hide a stopped service or a failed second adapter.
touch /tmp/blocked
./install.sh >/tmp/install-log 2>/tmp/start-log
grep -q 'rfkill unblock 90' /tmp/start-log
grep -q 'Xax installed' /tmp/install-log
if grep -qi replug /tmp/start-log; then exit 1; fi
touch /tmp/inactive /tmp/offline
if ./install.sh >/tmp/install-log 2>/tmp/start-log; then exit 1; fi
grep -q 'Xbox adapter 2-1 did not come online' /tmp/start-log
grep -q 'Xbox adapter 2-2 did not come online' /tmp/start-log
rm /tmp/blocked /tmp/inactive /tmp/offline

# A stale response from another backend cannot satisfy readiness.
touch /tmp/direct
if ./install.sh >/tmp/install-log 2>/tmp/start-log; then exit 1; fi
grep -q 'Xbox adapter 2-1 did not come online' /tmp/start-log
[[ $(wc -l < /tmp/start-log) == 1 ]]

# Direct USB is per product, selected by digest, and can be repeated.
ln -sfn /sys/bus/usb/drivers/usbfs "$original/driver"
./install.sh --usb-firmware member.bin --usb-firmware integrated.bin
cmp member.bin "$state/usb-02e6.bin"
cmp integrated.bin "$state/usb-091e.bin"
[[ ! -e $state/usb-02fe.bin ]]
grep -Fxq 'ExecStart=/usr/local/bin/xax serve %f --direct-usb 02e6 091e' "$unit"
grep -Fxq 'alias usb:v045Ep02E6* off' "$alias_file"
grep -Fxq 'alias usb:v045Ep091E* off' "$alias_file"
[[ $(wc -l < "$alias_file") == 2 ]]
grep -Fq 'ATTR{idProduct}=="091e"' "$rule"
check_activation 045e:02e6 045e:02fe 045e:02f9 045e:091e
if [[ -n $real_udev ]] && "$real_udev" --help | grep -q verify; then "$real_udev" verify "$rule"; fi
: > /tmp/systemctl-log
echo invalid > bad.bin
if ./install.sh --reinstall --usb-firmware bad.bin; then exit 1; fi
if ./install.sh --usb-firmware member.bin --usb-firmware member.bin; then exit 1; fi
cp packaging/usb.sha256 saved-checksums
sed -n 's/02e6\.bin$/02f9.bin/p' saved-checksums >> packaging/usb.sha256
if ./install.sh --usb-firmware member.bin; then exit 1; fi
mv saved-checksums packaging/usb.sha256
if ./install.sh --usb-firmware; then exit 1; fi
if ./install.sh --usb-firmware https://example.invalid/binary; then exit 1; fi
[[ ! -s /tmp/systemctl-log && ! -e /tmp/network-log ]]
cmp member.bin "$state/usb-02e6.bin"

# Switching away from a running direct image needs a cold replug. Never
# stop the old binary with a live dongle or leave a half-migrated unit.
for option in '' --reinstall; do
    if ./install.sh ${option:+"$option"} >/tmp/install-log 2>/tmp/start-log; then exit 1; fi
    grep -q 'Unplug Xbox adapter 2-1' /tmp/start-log
    grep -Fq -- '--direct-usb 02e6 091e' "$unit"
    if grep -q '^stop ' /tmp/systemctl-log; then exit 1; fi
done

# A port reused by a Wi-Fi card during startup must be skipped.
rm /tmp/direct
ln -sfn "$driver" "$original/driver"
rm "$slim/driver"
printf '#!/bin/sh\necho 0e8d > /sys/devices/hub/2-2/idVendor\n' > bin/sleep
./install.sh
[[ ! -e $alias_file ]]
cmp member.bin "$state/usb-02e6.bin"
cmp packaging/xax@.service "$unit"
cmp packaging/80-xax.rules "$rule"
slim_unit=$(systemd-escape --path --template=xax@.service "${slim%/*}")
starts=$(grep -Fxc -- "--no-block start $slim_unit" /tmp/systemctl-log)
./install.sh
[[ $(grep -Fxc -- "--no-block start $slim_unit" /tmp/systemctl-log) == "$starts" ]]
echo 045e > "${slim%/*}/idVendor"
ln -s "$driver" "$slim/driver"
rm bin/sleep
wifi_unit=$(systemd-escape --path --template=xax@.service "${wifi%/*}")
if grep -Fq "$wifi_unit" /tmp/systemctl-log; then exit 1; fi
./install.sh --reinstall
[[ $(/usr/local/bin/xax) == two && ! -e $managed && ! -e $state/usb-02e6.bin ]]
[[ ! -e $trust ]]
mkdir -p /{etc,run}/systemd/system/multi-user.target.wants
touch "$state/wifi-dedicated"
ln -s "$supplement" /etc/systemd/system/multi-user.target.wants/xax-wifi@wlan7.service
ln -s "$supplement" /run/systemd/system/multi-user.target.wants/xax-wifi@wlan8.service
# Upgrade enabled instances without starting them or taking over another radio.
mkdir -p /sys/class/net/wlan7/phy80211
echo 02:11:22:33:44:55 > /sys/class/net/wlan7/phy80211/macaddress
: > /tmp/systemctl-log
./install.sh
grep -Fxq -- '--no-reload enable --quiet xax-wifi@wlan7.service' /tmp/systemctl-log
grep -Fxq -- '--no-reload --runtime enable --quiet xax-wifi@wlan8.service' /tmp/systemctl-log
test "$(< "$state/wifi-radio")" = 'wlan7 02:11:22:33:44:55'
echo 02:11:22:33:44:66 > /sys/class/net/wlan7/phy80211/macaddress
./install.sh
test "$(< "$state/wifi-radio")" = 'wlan7 02:11:22:33:44:55'
# An unsuccessful removal must leave the receipt available for a retry.
touch /tmp/trigger-failure
: > /tmp/systemctl-log
if ./uninstall.sh >/tmp/uninstall-log 2>&1; then exit 1; fi
[[ -f $state/installed-files && -x /usr/local/bin/xax ]]
if grep -qE '^(try-restart|--no-block start) ' /tmp/systemctl-log; then exit 1; fi
rm /tmp/trigger-failure
./uninstall.sh
test ! -e "$state/wifi-radio"
grep -Fxq 'disable xax-wifi@wlan7.service' /tmp/systemctl-log
grep -Fxq 'disable --runtime xax-wifi@wlan8.service' /tmp/systemctl-log
grep -Fxq 'stop xax-gamepads.service' /tmp/systemctl-log
[[ ! -e $supplement && ! -e $gamepads && ! -e $tray ]]
./uninstall.sh
[[ ! -e $trust && ! -e $licenses ]]
[[ ! -e $sleep_unit && ! -e $sleep_wants ]]
[[ ! -e /usr/local/bin/xax && ! -e $unit && ! -e $rule && ! -e $managed ]]
[[ ! -e /usr/local/lib/modprobe.d/80-xax-adapter.conf && ! -e /var/lib/xax ]]
cmp member.bin /usr/lib/firmware/xax/02e6.bin
[[ $(cat "$shared") == 'pre-existing firmware' ]]
echo unrelated > /usr/local/bin/xax
if ./install.sh; then exit 1; fi
[[ $(cat /usr/local/bin/xax) == unrelated && ! -e $unit && ! -e /var/lib/xax ]]
keep=/etc/atomic-update.conf.d/xax.conf
[[ ! -e $keep ]]
# SteamOS must leave /usr alone and run all units from root-owned storage.
echo ID=steamos > /etc/os-release
mkdir -p src firmware/wake
cp -r /tmp/src/firmware/wake/mt76x2 firmware/wake/
cp -r /tmp/src/src/trust src/
# Local verification inputs must never enter the build archive.
touch src/trust/local.{pem,der,sys}
touch Cargo.lock
cat > bin/podman <<'EOF'
#!/bin/bash
set -eu
[[ $* == 'run --rm -i --env XAX_REVISION= docker.io/library/rust:'*'-bookworm bash '* ]]
tar -tf - > /tmp/build-inputs
grep -qx Cargo.lock /tmp/build-inputs
grep -qx build.rs /tmp/build-inputs
cat build-input
EOF
chmod +x bin/podman
# Respect a configuration file placed here by the administrator.
mkdir -p /etc/atomic-update.conf.d
echo unrelated > "$keep"
if ./install.sh; then exit 1; fi
[[ $(cat "$keep") == unrelated && ! -e /var/lib/xax ]]
mv "$keep" /etc/atomic-update.conf.d/other.conf
./install.sh
deck=/var/lib/xax
[[ $("$deck/xax") == two && $(cat /usr/local/bin/xax) == unrelated ]]
cmp LICENSE "$deck/LICENSE"
[[ ! -e $deck/02fe.bin ]]
[[ ! -e $deck/xax-trust.pem ]]
cmp packaging/80-xax.rules /etc/udev/rules.d/80-xax.rules
[[ ! -e /etc/modprobe.d/80-xax-adapter.conf ]]
grep -Fxq 'ExecStart=/var/lib/xax/xax wifi run %I --auto' /etc/systemd/system/xax-wifi@.service
grep -Fxq 'ExecStopPost=/var/lib/xax/xax wifi restore %I' /etc/systemd/system/xax-wifi@.service
grep -Fxq 'ExecStart=/var/lib/xax/xax hold-gamepads' /etc/systemd/system/xax-gamepads.service
grep -Fxq 'Exec=/var/lib/xax/xax tray' "$tray"
grep -Fxq "$tray" "$keep"
grep -Fxq '/etc/systemd/system/xax-gamepads.service' "$keep"
grep -Fxq 'ExecStart=/var/lib/xax/xax serve %f' /etc/systemd/system/xax@.service
grep -Fxq 'ExecStart=-/var/lib/xax/xax prepare-sleep' /etc/systemd/system/xax-sleep.service
# Include the optional per-model alias in both simulated system updates.
./install.sh --usb-firmware integrated.bin
cmp integrated.bin "$deck/usb-091e.bin"
grep -Fxq 'alias usb:v045Ep091E* off' /etc/modprobe.d/80-xax-adapter.conf
grep -Fxq 'ExecStart=/var/lib/xax/xax serve %f --direct-usb 091e' /etc/systemd/system/xax@.service
if grep -q '^/usr/' "$deck/installed-files"; then exit 1; fi
# Model two successive SteamOS /etc migrations using holo-sync-var's filters.
# Omit Valve's built-in list so Xax must retain every one of its own files.
grep -Fxq "$keep" "$deck/installed-files"
touch /etc/udev/rules.d/unrelated.rules
from=/etc
for to in /tmp/update1 /tmp/update2; do
    sed 's|^/etc||' "$from/atomic-update.conf.d/xax.conf" > /tmp/filter
    rsync -a --prune-empty-dirs --include='*/' --include-from=/tmp/filter --exclude='*' "$from/" "$to/"
    while read -r path; do
        [[ $path == /etc/* ]] || continue
        cmp "$path" "$to/${path#/etc/}"
    done < "$deck/installed-files"
    [[ ! -e $to/udev/rules.d/unrelated.rules && ! -e $to/atomic-update.conf.d/other.conf ]]
    from=$to
done
# Upgrade a pre-keep-list installation after a partial /etc migration.
sed -i '\|^/etc/atomic-update.conf.d/xax.conf$|d' "$deck/installed-files"
rm "$keep" /etc/udev/rules.d/80-xax.rules
./install.sh
cmp packaging/xax.conf "$keep"
cmp packaging/80-xax.rules /etc/udev/rules.d/80-xax.rules
[[ ! -e /etc/modprobe.d/80-xax-adapter.conf ]]
# Only Rust sources, manifests, the RAM program and USB checksums ship with the build.
grep -Fxq firmware/wake/mt76x2/ram.text /tmp/build-inputs
grep -Fxq firmware/wake/mt76x2/ram.constants /tmp/build-inputs
grep -Fxq src/trust/pins.rs /tmp/build-inputs
if grep -Eq '\.(bin|pem|der|crt|cer|sys)$' /tmp/build-inputs; then exit 1; fi
grep -qx packaging/usb.sha256 /tmp/build-inputs
./install.sh --reinstall
[[ ! -e $deck/xax-trust.pem ]]
cmp packaging/xax.conf "$keep"
./uninstall.sh
[[ ! -e $keep && $(cat /etc/atomic-update.conf.d/other.conf) == unrelated ]]
[[ ! -e $deck && ! -e /etc/udev/rules.d/80-xax.rules && ! -e /etc/systemd/system/xax@.service ]]
[[ ! -e /etc/modprobe.d/80-xax-adapter.conf && ! -e /etc/systemd/system/xax-sleep.service ]]
[[ ! -e /etc/systemd/system/xax-gamepads.service && ! -e $tray ]]
[[ ! -e /tmp/network-log && ! -e /tmp/module-log && ! -s $driver/unbind && $wifi/driver -ef $driver ]]
echo 'Installation lifecycle passed.'
TEST
