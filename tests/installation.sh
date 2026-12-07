#!/usr/bin/env bash
# Run the public scripts against a disposable system tree, without USB or root.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
bwrap --unshare-user --uid 0 --gid 0 --unshare-pid --die-with-parent \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp \
    --tmpfs /sys --tmpfs /usr/local --tmpfs /usr/lib/firmware --tmpfs /var/lib \
    --tmpfs /etc \
    --ro-bind "$repo" /tmp/src --chdir /tmp -- bash -euo pipefail <<'TEST'
mkdir -p checkout/bin /sys/devices/hub/{2-1,2-2} /usr/local/bin
cd checkout
cp /tmp/src/{install.sh,uninstall.sh,Cargo.toml,LICENSE} .
cp -r /tmp/src/packaging .
echo ID=fedora > /etc/os-release
mkdir -p .xax-local
printf 'test trust bundle\n' > .xax-local/xax-trust.pem
read -r pin _ < <(sha256sum .xax-local/xax-trust.pem)
grep -Eq '^readonly digest=[0-9a-f]{64}$' packaging/fetch-trust.sh
sed -i "s/^readonly digest=.*/readonly digest=$pin/" packaging/fetch-trust.sh
trust=/usr/local/share/xax/xax-trust.pem
licenses=/usr/local/share/licenses/xax
export PATH="$PWD/bin:$PATH"
# Never call a real package manager in the disposable system.
for tool in apt-get dnf; do
    printf '#!/bin/sh\nexit 99\n' > "bin/$tool"
done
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
if [ "$1" = try-restart ] && [ -e /tmp/fast-claim ]; then
    ln -sfn /sys/bus/usb/drivers/usbfs /sys/devices/hub/2-1/2-1:1.0/driver
fi
if [ "$1 $2" = "--no-block restart" ] && [ -e /tmp/recover ]; then
    test "$3" = "$(cat /tmp/recover)" || exit 1
    ln -sfn /sys/bus/usb/drivers/usbfs /sys/devices/hub/2-2/2-2:1.0/driver
fi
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
        --attr-match=idProduct=02fe) echo /sys/devices/hub/2-2 ;;
    esac
elif [ "$1" = info ]; then
    echo 'OTHER_PROPERTY=1'
    echo 'SYSTEMD_WANTS=other.service xax@.service'
fi
EOF
cat > bin/curl <<'EOF'
#!/bin/bash
cp fixture.tar "${@: -2:1}"
EOF
chmod +x bin/*

printf 'firmware from the catalog\n' > member.bin
tar cf fixture.tar member.bin
read -r digest _ < <(sha256sum member.bin)
printf '%s member.bin %s https://example.invalid/cab\n' 02e6 "$digest" 02fe "$digest" > packaging/firmware.list
shared=/usr/lib/firmware/other-driver.bin
managed=/usr/lib/firmware/xax/02fe.bin
rule=/usr/local/lib/udev/rules.d/80-xax.rules
unit=/usr/local/lib/systemd/system/xax@.service
printf 'pre-existing firmware\n' > "$shared"
mkdir -p /usr/lib/firmware/xax
cp member.bin /usr/lib/firmware/xax/02e6.bin
printf '#!/bin/sh\necho one\n' > build-input
# A configured default target must never cause an old host binary to be installed.
export CARGO_BUILD_TARGET=other-linux
mkdir -p target/release
printf '#!/bin/sh\necho stale\n' > target/release/xax
./install.sh
[[ $(/usr/local/bin/xax) == one ]]
[[ ! -e /tmp/module-log ]]
cmp .xax-local/xax-trust.pem "$trust"
cmp LICENSE "$licenses/LICENSE"
echo damaged > "$trust"
echo damaged > "$licenses/LICENSE"
cmp member.bin "$managed"
cmp member.bin /usr/lib/firmware/xax/02e6.bin
if grep -q '^--no-block start ' /tmp/systemctl-log; then exit 1; fi

# A broken cache plus a bad trust download must leave the running install alone.
mv .xax-local/xax-trust.pem good-trust
if ./install.sh --reinstall; then exit 1; fi
[[ $(/usr/local/bin/xax) == one && -f $rule ]]
if grep -Fxq 'stop xax@*.service' /tmp/systemctl-log; then exit 1; fi
mv good-trust .xax-local/xax-trust.pem

# An update repairs firmware and trust material and starts both present devices.
touch /tmp/plugged
slim=/sys/devices/hub/2-2/2-2:1.0
original=/sys/devices/hub/2-1/2-1:1.0
echo 045e > "${original%/*}/idVendor"
echo 02e6 > "${original%/*}/idProduct"
echo 045e > "${slim%/*}/idVendor"
echo 02fe > "${slim%/*}/idProduct"
driver=/sys/bus/usb/drivers/mt76x2u
refcnt=/sys/module/mt76x2u/refcnt
mkdir -p "$driver" "${refcnt%/*}"
echo 0 > "$refcnt"
cat > build-input <<'EOF'
#!/bin/sh
if [ "$1" = status ]; then
    test "$2" = --port && test "$4" = --json || exit 1
    echo "$3" >> /tmp/status-ports
    if [ -f /tmp/offline ]; then
        echo '{"adapters":[{"online":false}]}'
    else
        echo '{"adapters":[{"online":true}]}'
    fi
else
    echo two
fi
EOF
for file in packaging/{xax@.service,80-xax.rules,80-xax-adapter.conf}; do
    echo '# second release' >> "$file"
done
echo damaged > "$managed"
obsolete=/usr/local/lib/modprobe.d/old-xax-test.conf
touch "$obsolete"
echo "$obsolete" >> /var/lib/xax/installed-files
./install.sh
[[ $(/usr/local/bin/xax) == two ]]
[[ ! -e /tmp/module-log ]]
[[ ! -e $obsolete ]]
cmp .xax-local/xax-trust.pem "$trust"
cmp LICENSE "$licenses/LICENSE"
mv .xax-local/xax-trust.pem saved-trust
cmp packaging/80-xax-adapter.conf /usr/local/lib/modprobe.d/80-xax-adapter.conf
cmp packaging/80-xax.rules "$rule"
cmp packaging/xax@.service "$unit"
sleep_unit=${unit%/*}/xax-sleep.service
sleep_wants=${unit%/*}/sleep.target.d/80-xax-sleep.conf
cmp packaging/xax-sleep.service "$sleep_unit"
cmp packaging/80-xax-sleep.conf "$sleep_wants"
cmp member.bin "$managed"
grep -Fxq 'try-restart xax@*.service' /tmp/systemctl-log
for device in /sys/devices/hub/*; do
    instance=$(systemd-escape --path --template=xax@.service "$device")
    grep -Fxq -- "--no-block start $instance" /tmp/systemctl-log
done

# A real Wi-Fi interface can share the module with both Xbox adapters.
# Leave it alone even when the kernel module reference count reads zero.
wifi=/sys/devices/hub/2-3/2-3:1.0
mkdir -p "$wifi" "$original" "$slim" /sys/bus/usb/drivers/usbfs
ln -s "$driver" "$wifi/driver"
ln -s "$wifi" "$driver/2-3:1.0"
echo 'usb:v0E8Dp7612d0100' > "$wifi/modalias"
touch "$driver/unbind"
ln -s "$driver" "$original/driver"
cat > bin/sleep <<'EOF'
#!/bin/sh
test "$1" = 0.1 || exit 1
ln -sfn /sys/bus/usb/drivers/usbfs /sys/devices/hub/2-1/2-1:1.0/driver
EOF
chmod +x bin/sleep
./install.sh 2>/tmp/takeover-log
[[ $original/driver -ef /sys/bus/usb/drivers/usbfs && ! -s /tmp/takeover-log ]]

[[ $(cat /tmp/status-ports) == 2-1 ]]
if grep -q '^--no-block restart ' /tmp/systemctl-log; then exit 1; fi

# A fast handoff during the initial restart must still verify readiness.
ln -sfn "$driver" "$original/driver"
touch /tmp/fast-claim
: > /tmp/status-ports
./install.sh
[[ $(cat /tmp/status-ports) == 2-1 ]]
rm /tmp/fast-claim

# Only the stuck adapter should be restarted. Require a live status reply.
ln -s "$driver" "$slim/driver"
printf '#!/bin/sh\necho wait >> /tmp/waits\n' > bin/sleep
systemd-escape --path --template=xax@.service "${slim%/*}" > /tmp/recover
./install.sh
[[ $slim/driver -ef /sys/bus/usb/drivers/usbfs ]]
[[ $(tail -1 /tmp/status-ports) == 2-2 ]]
[[ $(grep -c '^--no-block restart ' /tmp/systemctl-log) == 1 ]]

# A usbfs claim alone is not a working radio. Do not report success.
ln -sfn "$driver" "$slim/driver"
touch /tmp/offline
if ./install.sh >/tmp/install-log 2>/tmp/takeover-log; then exit 1; fi
grep -q 'Xbox adapter 2-2 did not come online' /tmp/takeover-log
if grep -q 'Xax installed' /tmp/install-log; then exit 1; fi
rm /tmp/offline /tmp/recover

# Both persistent failures must be reported, with one retry per adapter.
ln -sfn "$driver" "$original/driver"
ln -sfn "$driver" "$slim/driver"
: > /tmp/waits
if ./install.sh 2>/tmp/takeover-log; then exit 1; fi
[[ $(wc -l < /tmp/waits) == 100 && $(wc -l < /tmp/takeover-log) == 2 ]]
[[ $(grep -c '^--no-block restart ' /tmp/systemctl-log) == 4 ]]

# A port reused by a Wi-Fi adapter during the grace period must be skipped.
printf '#!/bin/sh\necho 0e8d > /sys/devices/hub/2-2/idVendor\n' > bin/sleep
rm "$original/driver"
./install.sh
[[ $(grep -c '^--no-block restart ' /tmp/systemctl-log) == 4 ]]
# The same stale udev result must not start a service on the next install.
slim_unit=$(systemd-escape --path --template=xax@.service "${slim%/*}")
starts=$(grep -Fxc -- "--no-block start $slim_unit" /tmp/systemctl-log)
./install.sh
[[ $(grep -Fxc -- "--no-block start $slim_unit" /tmp/systemctl-log) == "$starts" ]]
echo 045e > "${slim%/*}/idVendor"
rm bin/sleep "$slim/driver"
wifi_unit=$(systemd-escape --path --template=xax@.service "${wifi%/*}")
if grep -Fq "$wifi_unit" /tmp/systemctl-log; then exit 1; fi

# A bad replacement must fail before a clean reinstall takes down the driver.
mkdir corrupt
echo 'bad download' > corrupt/member.bin
tar cf fixture.tar -C corrupt member.bin
echo 'damaged cache' > "$managed"
if ./install.sh --reinstall; then exit 1; fi
[[ $(/usr/local/bin/xax) == two && -f $rule ]]
if grep -Fxq 'stop xax@*.service' /tmp/systemctl-log; then exit 1; fi
tar cf fixture.tar member.bin
./install.sh --reinstall
grep -Fxq 'stop xax@*.service' /tmp/systemctl-log
cmp member.bin "$managed"
[[ $(/usr/local/bin/xax) == two ]]

cmp saved-trust "$trust"
./uninstall.sh
./uninstall.sh
[[ ! -e $trust && ! -e $licenses ]]
mv saved-trust .xax-local/xax-trust.pem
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
# SteamOS must leave /usr alone and run both units from root-owned storage.
echo ID=steamos > /etc/os-release
mkdir src
touch Cargo.lock
cat > bin/podman <<'EOF'
#!/bin/bash
set -eu
[[ $* == 'run --rm -i docker.io/library/rust:'*'-bookworm bash '* ]]
tar -tf - > /tmp/build-inputs
grep -qx Cargo.lock /tmp/build-inputs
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
cmp member.bin "$deck/02fe.bin"
cmp .xax-local/xax-trust.pem "$deck/xax-trust.pem"
cmp packaging/80-xax.rules /etc/udev/rules.d/80-xax.rules
cmp packaging/80-xax-adapter.conf /etc/modprobe.d/80-xax-adapter.conf
grep -Fxq 'ExecStart=/var/lib/xax/xax serve %f' /etc/systemd/system/xax@.service
grep -Fxq 'ExecStart=-/var/lib/xax/xax prepare-sleep' /etc/systemd/system/xax-sleep.service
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
rm "$keep" /etc/udev/rules.d/80-xax.rules /etc/modprobe.d/80-xax-adapter.conf
./install.sh
cmp packaging/xax.conf "$keep"
cmp packaging/80-xax.rules /etc/udev/rules.d/80-xax.rules
cmp packaging/80-xax-adapter.conf /etc/modprobe.d/80-xax-adapter.conf
# Reuse the installed trust and firmware even when downloads are unavailable.
mv .xax-local/xax-trust.pem saved-trust
mv fixture.tar saved.tar
./install.sh --reinstall
cmp saved-trust "$deck/xax-trust.pem"
cmp packaging/xax.conf "$keep"
./uninstall.sh
[[ ! -e $keep && $(cat /etc/atomic-update.conf.d/other.conf) == unrelated ]]
[[ ! -e $deck && ! -e /etc/udev/rules.d/80-xax.rules && ! -e /etc/systemd/system/xax@.service ]]
[[ ! -e /etc/modprobe.d/80-xax-adapter.conf && ! -e /etc/systemd/system/xax-sleep.service ]]
[[ ! -e /tmp/module-log && ! -s $driver/unbind && $wifi/driver -ef $driver ]]
echo 'Installation lifecycle passed.'
TEST
