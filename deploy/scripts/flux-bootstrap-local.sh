#!/usr/bin/env bash
# Point Flux at this repo. Requires a k3d cluster and a GitHub token.
# Does not print the token.
set -euo pipefail

if ! command -v flux >/dev/null 2>&1; then
  echo "flux CLI is not installed" >&2
  exit 1
fi
if [[ -z "${GITHUB_TOKEN:-}" ]]; then
  echo "GITHUB_TOKEN is required for flux bootstrap github" >&2
  exit 1
fi

flux bootstrap github \
  --owner=ahmdelemam \
  --repository=theloop \
  --branch=main \
  --path=deploy/clusters/local \
  --personal

kubectl apply -f deploy/clusters/local/the-loop.yaml
