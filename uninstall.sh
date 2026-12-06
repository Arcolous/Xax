#!/usr/bin/env bash
set -euo pipefail

case "$#:${1:-}" in
    0:) ;;
    1:--help) echo 'Usage: ./uninstall.sh'; exit 0 ;;
    *) echo 'Usage: ./uninstall.sh' >&2; exit 2 ;;
esac
cd -- "$(dirname -- "$0")"
exec packaging/deploy.sh uninstall
