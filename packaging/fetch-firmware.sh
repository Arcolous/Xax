#!/usr/bin/env bash
# Emit only the verified firmware bytes on stdout. Called by install.sh and
# embedded in xax so a standalone binary can also bring up a missing adapter.
set -euo pipefail
member=$1
digest=$2
url=$3
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT

curl --fail --silent --show-error --location --retry 2 --connect-timeout 10 --max-time 60 \
    --proto '=https' --proto-redir '=https' --output "$work/driver.cab" "$url"
bsdtar -xOf "$work/driver.cab" "$member" > "$work/image.bin"
if ! sha256sum --check --status <<< "$digest  $work/image.bin"; then
    echo "Firmware checksum mismatch for $member" >&2
    exit 1
fi
cat -- "$work/image.bin"
