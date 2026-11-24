#!/usr/bin/env bash
# Create the Restate request-identity key outside Helm and git.
# The private key is written mode 0600 under artifacts/ and, when a cluster
# is reachable, into the restate-identity Secret. Values are not printed.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
dir="$root/artifacts/restate-identity"
mkdir -p "$dir"
chmod 700 "$dir"

if [[ ! -f "$dir/private.pem" ]]; then
  openssl genpkey -algorithm ED25519 -out "$dir/private.pem"
  chmod 600 "$dir/private.pem"
fi

python3 - "$dir/private.pem" "$dir/public-key" <<'PY'
import pathlib, subprocess, sys
out = subprocess.check_output(
    ["openssl", "pkey", "-in", sys.argv[1], "-pubout", "-outform", "DER"]
)
raw = out[-32:]
alphabet = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz"
n = int.from_bytes(raw, "big")
chars = []
while n:
    n, rem = divmod(n, 58)
    chars.append(alphabet[rem])
pad = 0
for byte in raw:
    if byte == 0:
        pad += 1
    else:
        break
text = "publickeyv1_" + ("1" * pad) + "".join(reversed(chars))
path = pathlib.Path(sys.argv[2])
path.write_text(text + "\n")
path.chmod(0o600)
PY

if kubectl get --raw=/readyz >/dev/null 2>&1; then
  kubectl create namespace the-loop --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl -n the-loop create secret generic restate-identity \
    --from-file=private.pem="$dir/private.pem" \
    --from-file=public_key="$dir/public-key" \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null
fi

echo "Restate request identity is in artifacts/restate-identity (values not printed)."
