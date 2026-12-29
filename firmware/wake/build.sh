#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Offline cross-build only. No USB access, firmware downloads or installation.
set -euo pipefail
export LC_ALL=C
cd "$(dirname "$0")/../.."
prefix=${CROSS_COMPILE:-nds32le-linux-}
output=${XAX_NDS_OUT:-target/wake/nds32}
sources=(entry.S selftest.c listener.c usb.c)
flags=()
link=()
if (( $# == 1 )) && [[ $1 == --rx ]]; then
    output+=/rx
    sources+=(rx.c)
    flags+=(-DXAX_WAKE_RX)
    link+=(--defsym=rx_build=1)
elif (( $# )); then
    echo "Usage: bash firmware/wake/build.sh [--rx]" >&2
    exit 2
fi
case "$("${prefix}gcc" -dumpmachine)" in
    nds32le-*) ;;
    *) echo "Set CROSS_COMPILE to a little-endian NDS32 toolchain prefix." >&2; exit 1 ;;
esac
mkdir -p "$output"
build=$(mktemp -d "$output/build-XXXXXXXX")
trap 'rm -rf -- "$build"' EXIT
# Avoid the default v3 instructions, compact encodings and optional extensions.
objects=()
for src in "${sources[@]}"; do
    objects+=("$build/${src%.*}.o")
    "${prefix}gcc" -std=c17 -Os -ffreestanding -fno-pic -fno-pie -fno-stack-protector \
        -march=v2 -mabi=2 -mcmodel=medium -mno-16-bit -mno-cmov -mno-v3push \
        -mno-ext-perf -mno-ext-perf2 -mno-ext-string -fstack-usage \
        -Wall -Wextra -Werror -pedantic "${flags[@]}" -c "firmware/wake/$src" -o "$build/${src%.*}.o"
done
"${prefix}ld" --no-relax --fatal-warnings "${link[@]}" -T firmware/wake/ram.ld \
    "${objects[@]}" -o "$build/ram.elf"
"${prefix}readelf" -h -r -W "$build/ram.elf" > "$build/layout"
grep -q 'Class:.*ELF32' "$build/layout"
grep -q 'Data:.*little endian' "$build/layout"
grep -q 'Machine:.*Andes' "$build/layout"
grep -q 'Entry point address:.*0x80000$' "$build/layout"
grep -q 'There are no relocations' "$build/layout"
"${prefix}nm" -u "$build/ram.elf" > "$build/undefined"
if [[ -s $build/undefined ]]; then
    cat "$build/undefined" >&2
    exit 1
fi
"${prefix}objdump" -d "$build/ram.elf" > "$build/ram.asm"
"${prefix}objcopy" -O binary -j .text "$build/ram.elf" "$build/ram.text"
"${prefix}objcopy" -O binary -j .rodata "$build/ram.elf" "$build/ram.constants"
"${prefix}size" "$build/ram.elf"
mv -- "$build"/ram.{elf,asm,text,constants} "$build"/*.{o,su} "$output/"
echo "Checked the freestanding NDS32 link in $output."
