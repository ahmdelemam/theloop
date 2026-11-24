#!/usr/bin/env bash
# Render every overlay. Config files live outside deploy/, so kustomize
# must be allowed to read them.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"
kustomize="${KUSTOMIZE:-kustomize}"

for overlay in local staging production; do
  out=$("$kustomize" build --load-restrictor LoadRestrictionsNone "deploy/overlays/$overlay")
  if [[ "$overlay" != "local" ]]; then
    if grep -q 'docker.sock' <<<"$out" || grep -q 'runAsUser: 0' <<<"$out"; then
      echo "$overlay overlay publishes the Docker socket or clears non-root" >&2
      exit 1
    fi
  fi
done
"$kustomize" build --load-restrictor LoadRestrictionsNone deploy/clusters/local >/dev/null
"$kustomize" build --load-restrictor LoadRestrictionsNone deploy/clusters/staging >/dev/null
"$kustomize" build --load-restrictor LoadRestrictionsNone deploy/clusters/production >/dev/null
echo "rendered local, staging, production, and cluster entrypoints"
