#!/usr/bin/env bash
set -euo pipefail

usage() {
    echo 'Usage: ./install.sh [--reinstall] [--skip-deps]'
    echo '  --reinstall   Remove the previous installation after preparing the release.'
    echo '  --skip-deps   Skip Fedora and Ubuntu system package installation.'
}
mode=install
install_deps=yes
for arg in "$@"; do
    case $arg in
        --reinstall) mode=reinstall ;;
        --skip-deps) install_deps=no ;;
        --help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done

cd -- "$(dirname -- "$0")"
. packaging/layout.sh
if [[ $install_deps == yes ]]; then
    bash packaging/install-dependencies.sh
fi
stage=$(realpath -- "$(mktemp -d)")
trap 'rm -rf -- "$stage"' EXIT

if [[ $ID == steamos ]]; then
    if (( EUID != 0 )); then
        echo 'SteamOS needs sudo for deployment. If you have no password, run passwd first.'
        sudo -v
    fi
    bash packaging/build-steamos.sh "$stage/xax"
else
    bash packaging/build-release.sh
    install -m 0755 target/release/xax "$stage/xax"
fi
install -m 0644 packaging/{80-xax-adapter.conf,80-xax.rules,xax@.service,xax-sleep.service,80-xax-sleep.conf} "$stage/"

if [[ $ID == steamos ]]; then
    install -m 0644 packaging/xax.conf "$stage/"
    sed -i "s|/usr/local/bin/xax|$binary|g" "$stage"/xax*.service
fi
install -m 0644 LICENSE "$stage/"
bash packaging/fetch-trust.sh > "$stage/xax-trust.pem"

# Prepare the entire release before touching a working installation.
while read -r pid member digest url; do
    [[ $pid == '#' ]] && continue
    name="${pid}.bin"
    firmware="$firmware_dir/$name"
    if [[ -f $firmware ]]; then
        cp -- "$firmware" "$stage/$name"
        if sha256sum --check --status <<< "$digest  $stage/$name"; then continue; fi
    fi
    echo "Fetching $name from Microsoft Update Catalog"
    bash packaging/fetch-firmware.sh "$member" "$digest" "$url" > "$stage/$name"
done < packaging/firmware.list

packaging/deploy.sh "$mode" "$stage"
