#!/usr/bin/env bash
# Create the the-loop k3d cluster (Phase 10 wires Flux in).
set -euo pipefail
k3d cluster create --config deploy/k3d/cluster.yaml
