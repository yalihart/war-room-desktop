#!/bin/bash
# sign.sh <dir> [--pubkey-hex HEX]
# Signs every <dir>/manifest-*.json with the ed25519 key in $WARROOM_UPDATE_SIGNING_KEY_PEM (PKCS#8 PEM), writing
# <manifest>.sig as 64 raw bytes (openssl pkeyutl -sign -rawin). Refuses to sign unless that key's public half equals
# UPDATE_PUBKEY in crates/warroom-update/src/config.rs (or --pubkey-hex, which only tests use).
# The key goes to a 0600 file in $RUNNER_TEMP and is removed on exit. Nothing here echoes it; never run this under `set -x`.
set -euo pipefail
set +x
dir=$1; shift
want=""
if [ "${1:-}" = "--pubkey-hex" ]; then want=$2; fi
root=$(cd "$(dirname "$0")/../.." && pwd)
if [ -z "$want" ]; then
  want=$(python3 - "$root/crates/warroom-update/src/config.rs" <<'PY'
import re, sys
src = open(sys.argv[1]).read()
m = re.search(r"pub const UPDATE_PUBKEY: \[u8; 32\] = \[([^\]]*)\];", src)
print(bytes(int(x) for x in m.group(1).replace("\n", " ").split(",") if x.strip()).hex())
PY
)
fi
: "${WARROOM_UPDATE_SIGNING_KEY_PEM:?WARROOM_UPDATE_SIGNING_KEY_PEM is not set}"
umask 077
tmp=$(mktemp -d "${RUNNER_TEMP:-/tmp}/wrkey.XXXXXX")
keyfile="$tmp/key.pem"
cleanup() { if [ -f "$keyfile" ]; then shred -u "$keyfile" 2>/dev/null || rm -f "$keyfile"; fi; rm -rf "$tmp"; }
trap cleanup EXIT
printf '%s\n' "$WARROOM_UPDATE_SIGNING_KEY_PEM" > "$keyfile"
chmod 600 "$keyfile"
have=$(openssl pkey -in "$keyfile" -pubout -outform DER 2>/dev/null | tail -c 32 | od -An -tx1 | tr -d ' \n')
if [ "$have" != "$want" ]; then
  echo "::error::the signing key does not match the public key embedded in the app (UPDATE_PUBKEY). Nothing was signed."
  exit 1
fi
n=0
for m in "$dir"/manifest-*.json; do
  openssl pkeyutl -sign -inkey "$keyfile" -rawin -in "$m" -out "$m.sig"
  [ "$(wc -c < "$m.sig")" -eq 64 ] || { echo "::error::unexpected signature size for $m"; exit 1; }
  n=$((n + 1))
done
[ "$n" -eq 3 ] || { echo "::error::expected 3 manifests, found $n"; exit 1; }
echo "signed $n manifests with the key whose public half is $want"
