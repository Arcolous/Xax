#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Run the real entry point with simulated package databases and stop at the build.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir bin packaging
cp "$repo/install.sh" .
cp "$repo/packaging/install-dependencies.sh" packaging/
sed 's|/etc/os-release|./os-release|g' "$repo/packaging/layout.sh" > packaging/layout.sh
cat > packaging/build-release.sh <<'SCRIPT'
echo build >> "$log"
exit 42
SCRIPT
export log="$work/log"
for tool in bash chmod dirname mktemp realpath rm; do
    ln -s "$(command -v "$tool")" "bin/$tool"
done
cat > bin/sudo <<'SCRIPT'
#!/bin/bash
[[ $1 == -- ]] || exit 1
shift
exec "$@"
SCRIPT
cat > bin/rpm <<'SCRIPT'
#!/bin/bash
[[ $* == '-q --quiet '* && " $absent " != *" $3 "* ]]
SCRIPT
cat > bin/dpkg-query <<'SCRIPT'
#!/bin/bash
[[ $1 == -W && $2 == '-f=${db:Status-Status}' ]] || exit 1
case " $absent " in
    *" $3 "*) echo config-files ;;
    *) echo installed ;;
esac
SCRIPT
for tool in dnf apt-get; do
    cat > "bin/$tool" <<'SCRIPT'
#!/bin/bash
echo "${0##*/} $*" >> "$log"
exit "${failure:-0}"
SCRIPT
done
chmod +x bin/{sudo,rpm,dpkg-query,dnf,apt-get}
export PATH="$work/bin"
check() {
    local expected=$1 code=$2 result=0
    shift 2
    : > "$log"
    ./install.sh "$@" || result=$?
    if [[ $result != "$code" || $(<"$log") != "$expected" ]]; then
        printf 'Unexpected exit %s and commands:\n%s\n' "$result" "$(<"$log")" >&2
        exit 1
    fi
}
echo 'ID=fedora' > os-release
export absent='gcc openssl-devel mt7xxx-firmware curl'
check $'dnf install -y gcc openssl-devel mt7xxx-firmware curl\nbuild' 42
printf '#!/bin/sh\nexit 1\n' > bin/curl
chmod +x bin/curl
# A working curl command may come from curl-minimal.
absent=curl check build 42
absent='libnotify polkit' check $'dnf install -y libnotify polkit\nbuild' 42
failure=17 check 'dnf install -y gcc openssl-devel mt7xxx-firmware' 17
printf 'ID="ubuntu"\nVERSION_ID="24.04"\n' > os-release
absent='libnotify-bin pkexec' check $'apt-get update\napt-get install -y --no-remove libnotify-bin pkexec\nbuild' 42
absent='libssl-dev linux-firmware linux-firmware-mediatek'
check $'apt-get update\napt-get install -y --no-remove libssl-dev linux-firmware\nbuild' 42 --reinstall
printf 'ID="ubuntu"\nVERSION_ID="26.04"\n' > os-release
check $'apt-get update\napt-get install -y --no-remove libssl-dev linux-firmware-mediatek\nbuild' 42
failure=17 check 'apt-get update' 17
check build 42 --skip-deps --reinstall
absent='' check build 42
echo 'ID=debian' > os-release
check build 42
echo 'Dependency selection passed.'
