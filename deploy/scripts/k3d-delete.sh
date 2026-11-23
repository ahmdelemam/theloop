#!/usr/bin/env bash
# Delete the k3d cluster. The local registry is left in place.
set -euo pipefail

k3d cluster delete the-loop
