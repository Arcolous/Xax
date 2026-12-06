#!/usr/bin/env bash
set -euo pipefail

usage() { echo 'Usage: ./install.sh [--reinstall]'; }
mode=install
case "$#:${1:-}" in
    0:) ;;
    1:--reinstall) mode=reinstall ;;
    1:--help) usage; exit 0 ;;
    *) usage >&2; exit 2 ;;
esac

cd -- "$(dirname -- "$0")"
stage=$(realpath -- "$(mktemp -d)")
trap 'rm -rf -- "$stage"' EXIT

bash packaging/build-release.sh
install -m 0755 target/release/xax "$stage/xax"
install -m 0644 packaging/{80-xax-adapter.conf,80-xax.rules,xax@.service,xax-sleep.service,80-xax-sleep.conf} "$stage/"

install -m 0644 LICENSE "$stage/"
bash packaging/fetch-trust.sh > "$stage/xax-trust.pem"

# Prepare the entire release before touching a working installation.
while read -r pid member digest url; do
    [[ $pid == '#' ]] && continue
    name="${pid}.bin"
    firmware="/usr/lib/firmware/xax/$name"
    if [[ -f $firmware ]]; then
        cp -- "$firmware" "$stage/$name"
        if sha256sum --check --status <<< "$digest  $stage/$name"; then continue; fi
    fi
    echo "Fetching $name from Microsoft Update Catalog"
    bash packaging/fetch-firmware.sh "$member" "$digest" "$url" > "$stage/$name"
done < packaging/firmware.list

packaging/deploy.sh "$mode" "$stage"
