#!/usr/bin/env bash
# Run the public scripts against a disposable system tree, without USB or root.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
bwrap --unshare-user --uid 0 --gid 0 --unshare-pid --die-with-parent \
    --ro-bind / / --dev /dev --proc /proc --tmpfs /run --tmpfs /tmp \
    --tmpfs /sys --tmpfs /usr/local --tmpfs /usr/lib/firmware --tmpfs /var/lib \
    --ro-bind "$repo" /tmp/src --chdir /tmp -- bash -euo pipefail <<'TEST'
mkdir -p checkout/bin /sys/devices/hub/{2-1,2-2} /usr/local/bin
cd checkout
cp /tmp/src/{install.sh,uninstall.sh,Cargo.toml,LICENSE} .
cp -r /tmp/src/packaging .
mkdir -p .xax-local
printf 'test trust bundle\n' > .xax-local/xax-trust.pem
read -r pin _ < <(sha256sum .xax-local/xax-trust.pem)
grep -Eq '^readonly digest=[0-9a-f]{64}$' packaging/fetch-trust.sh
sed -i "s/^readonly digest=.*/readonly digest=$pin/" packaging/fetch-trust.sh
trust=/usr/local/share/xax/xax-trust.pem
licenses=/usr/local/share/licenses/xax
export PATH="$PWD/bin:$PATH"
cat > bin/rustc <<'EOF'
#!/bin/sh
echo 'rustc 999.0.0'
EOF
cat > bin/cargo <<'EOF'
#!/bin/sh
if [ "$1" = --version ]; then echo 'cargo 999.0.0'; exit 0; fi
mkdir -p target/release
cp build-input target/release/xax
EOF
cat > bin/systemctl <<'EOF'
#!/bin/sh
echo "$*" >> /tmp/systemctl-log
EOF
cat > bin/udevadm <<'EOF'
#!/bin/bash
if [ "$1" = trigger ] && [ -f /tmp/plugged ]; then
    case "${!#}" in
        --attr-match=idProduct=02e6) echo /sys/devices/hub/2-1 ;;
        --attr-match=idProduct=02fe) echo /sys/devices/hub/2-2 ;;
    esac
elif [ "$1" = info ]; then
    echo 'xax@.service'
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
./install.sh
[[ $(/usr/local/bin/xax) == one ]]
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
printf '#!/bin/sh\necho two\n' > build-input
for file in packaging/{xax@.service,80-xax.rules,80-xax-adapter.conf}; do
    echo '# second release' >> "$file"
done
echo damaged > "$managed"
obsolete=/usr/local/lib/modprobe.d/old-xax-test.conf
touch "$obsolete"
echo "$obsolete" >> /var/lib/xax/installed-files
./install.sh
[[ $(/usr/local/bin/xax) == two ]]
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
echo 'Installation lifecycle passed.'
TEST
