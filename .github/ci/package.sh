#!/usr/bin/env bash
# Build archives from the checked-out commit and the tested native executable.
set -euo pipefail
cd -- "$(dirname -- "$0")/../.."
out=$(realpath -m -- "${1:?output directory required}")
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]]
if [[ ${GITHUB_REF_TYPE:-} == tag ]]; then
    if [[ $GITHUB_REF_NAME != "v$version" ]]; then
        echo "Tag $GITHUB_REF_NAME does not match Cargo.toml v$version" >&2
        exit 1
    fi
else
    version="$version-$(git rev-parse --short=12 HEAD)"
fi
arch=$(uname -m)
case "$arch" in x86_64|aarch64) ;; *) exit 1 ;; esac
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$out"
bundle() {
    local name=$1
    (
        cd "$work"
        tar -cf "$name.tar" "$name"
        gzip -n -c "$name.tar" > "$name.tar.gz"
        zip -q -y -r "$name.zip" "$name"
        zip -q "$name.tar.zip" "$name.tar"
        # Round-trip every format and compare contents, including hidden files.
        mkdir check
        unzip -q "$name.zip" -d check
        diff -qr "$name" "check/$name"
        unzip -p "$name.tar.zip" "$name.tar" | cmp - "$name.tar"
        gzip -dc "$name.tar.gz" | cmp - "$name.tar"
        tar --compare -f "$name.tar"
        if [[ -f "$name/xax" ]]; then
            "check/$name/xax" --help >/dev/null
        else
            test -x "check/$name/install.sh"
            test -x "check/$name/packaging/deploy.sh"
        fi
        mv "$name.zip" "$name.tar.gz" "$name.tar.zip" "$out/"
        rm -rf check
    )
}

if [[ $arch == x86_64 ]]; then
    # Never archive the working tree, local credentials, captures or vendor images.
    git ls-tree -r --name-only HEAD > "$work/files"
    if grep -Ei '(^|/)(target|\.xax-local|fixtures|\.git)(/|$)|\.(bin|pem|der|crt|key|cab|pcap(ng)?)$' "$work/files"; then
        echo 'Unexpected private or generated file in release tree' >&2
        exit 1
    fi
    source_name="xax-$version-source"
    git archive --prefix="$source_name/" HEAD | tar -xf - -C "$work"
    bundle "$source_name"
fi

name="xax-$version-linux-$arch"
mkdir -p "$work/$name/assets"
install -m 0755 target/release/xax "$work/$name/xax"
install -m 0644 README.md LICENSE "$work/$name/"
install -m 0644 assets/xax.svg "$work/$name/assets/"
bundle "$name"
