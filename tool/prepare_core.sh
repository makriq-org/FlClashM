#!/usr/bin/env bash
set -euo pipefail

# Recreate Go vendor dependencies from go.mod/go.sum; never modify the shared module cache.
task_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$task_root/core"
go mod vendor
