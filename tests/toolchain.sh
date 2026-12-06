#!/usr/bin/env bash
# Exercise the release build with isolated toolchains and no network access.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
fixture=$(mktemp -d)
trap 'rm -rf -- "$fixture"' EXIT
cd "$fixture"
mkdir -p bin managed home
export HOME="$fixture/home" XDG_CACHE_HOME="$fixture/cache" fixture
unset CARGO_HOME RUSTUP_HOME RUSTC
for tool in bash sh sed sort dirname mkdir mktemp rm cp chmod; do
    ln -s "$(command -v "$tool")" "bin/$tool"
done

cat > bin/curl <<'EOF'
#!/bin/bash
set -eu
[[ ${*: -3:1} == https://sh.rustup.rs && ${*: -2:1} == -o ]]
echo download >> "$fixture/log"
cp "$fixture/bootstrap" "${!#}"
EOF
cat > bootstrap <<'EOF'
set -eu
[ "$*" = "-y --no-modify-path --default-toolchain none" ]
mkdir -p "$CARGO_HOME/bin"
cp "$fixture/fake-rustup" "$CARGO_HOME/bin/rustup"
EOF
cat > fake-rustup <<'EOF'
#!/bin/bash
set -eu
case "$*" in
    "which --toolchain $required rustc")
        [[ -x "$fixture/managed/rustc" ]] && echo "$fixture/managed/rustc" ;;
    "toolchain install $required --profile minimal")
        cp "$fixture/bin/sh" "$fixture/managed/rustc"
        echo install >> "$fixture/log" ;;
    *) exit 1 ;;
esac
EOF
cat > managed/cargo <<'EOF'
#!/bin/bash
set -eu
[[ $RUSTC == "$fixture/managed/rustc" && $(command -v rustc) == "$RUSTC" ]]
[[ $* == 'build --release --locked --target-dir target' ]]
echo build >> "$fixture/log"
EOF
chmod +x bin/curl fake-rustup managed/cargo
required=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' "$repo/Cargo.toml")
export required PATH="$fixture/bin"
build="$repo/packaging/build-release.sh"

# No tools installed, followed by an offline rebuild using the private cache.
bash "$build"
bash "$build"
[[ $(<log) == $'download\ninstall\nbuild\nbuild' ]]

# An older distro toolchain precedes Rustup's tools on PATH.
for tool in rustc cargo; do
    printf '#!/bin/sh\n[ "$1" = --version ] && echo "%s 1.9.0"\n' "$tool" > "bin/$tool"
    chmod +x "bin/$tool"
done
cp fake-rustup bin/rustup
rm managed/rustc
: > log
bash "$build"
[[ $(<log) == $'install\nbuild' ]]
echo 'Toolchain selection passed.'
