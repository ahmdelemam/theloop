#!/usr/bin/env bash
# Create the local registry and the the-loop k3d cluster.
# The registry is separate so images survive `make cluster-down`.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

k3d registry create the-loop-registry.localhost --port 5111 2>/dev/null || true
k3d cluster create --config deploy/k3d/cluster.yaml
kubectl config use-context k3d-the-loop
bash deploy/scripts/restate-identity.sh
