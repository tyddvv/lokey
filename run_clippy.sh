#!/usr/bin/env bash
# Runs Clippy across all workspace crates and targets with strict kernel warnings-as-errors.
# Mirrors Neon's `./run_clippy.sh` workflow for local development and CI parity.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "${REPO_ROOT}"

exec cargo clippy \
    --workspace \
    --all-targets \
    --all-features \
    "$@" \
    -- \
    -D warnings
