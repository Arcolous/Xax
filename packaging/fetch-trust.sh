#!/usr/bin/env bash
# Emit the pinned public trust bundle. No downloaded program is executed.
set -euo pipefail
readonly digest=dfced95254ec9ee0b3224f2eb84fb2800a440160668b48eacf93bf337afc3e81
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
verify() { sha256sum --check --status <<< "$1  $2"; }
for file in /var/lib/xax/xax-trust.pem /usr/local/share/xax/xax-trust.pem .xax-local/xax-trust.pem; do
    if [[ -f $file ]] && cp -- "$file" "$work/bundle" && verify "$digest" "$work/bundle"; then
        cat "$work/bundle"
        exit 0
    fi
done

fetch() {
    local path="$work/$1"
    curl --fail --silent --show-error --location --retry 2 --connect-timeout 10 --max-time 60 \
        --proto '=https' --proto-redir '=https' --output "$path" "$3"
    verify "$2" "$path" || { echo "Trust input checksum mismatch for $1" >&2; exit 1; }
}
fetch poseidon.crt 6f3b4af8b38269075d72c11ca35953753889a1d1010a1e12ea3aef666f81c0ef \
    https://www.microsoft.com/pkiops/certs/Poseidon%20Accessory%20Authentication%20PCA%202013.crt
fetch root.crt 437d53dafa52b165bb2fc919f06bfc7dca1aa4a95455d072e23602df9eeb1c15 \
    https://www.microsoft.com/pkiops/certs/Microsoft%20IEB%20Services%20RSA%20Root%202013.crt
fetch devauthe.sys d6530f4b70fdfb0505696aadafb2c0686de6029186373505547509d48f0d24d9 \
    https://msdl.microsoft.com/download/symbols/devauthe.sys/2FB8C01A15000/devauthe.sys

pem() {
    printf '%s\n' "-----BEGIN $1-----"
    base64 -w 64
    printf '%s\n' "-----END $1-----"
}
extract() { dd if="$work/devauthe.sys" bs=1 skip="$1" count="$2" status=none; }
{
    pem CERTIFICATE < "$work/poseidon.crt"
    pem CERTIFICATE < "$work/root.crt"
    # Xbox accessory class issuers 001 through 005, in issuer order.
    for offset in 41120 42704 44288 37952 39536; do
        extract "$offset" 1580 | pem CERTIFICATE
    done
    # DER SubjectPublicKeyInfo for a P-256 point with uncompressed X and Y.
    {
        printf '\x30\x59\x30\x13\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07\x03\x42\x00\x04'
        extract 45904 64
    } | pem 'PUBLIC KEY'
} > "$work/bundle"
verify "$digest" "$work/bundle" || { echo 'Invalid accessory trust bundle' >&2; exit 1; }
cat "$work/bundle"
