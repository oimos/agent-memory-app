#!/usr/bin/env bash
# Run the full automated suite (unit + Phase 1-4 acceptance). Synthetic fixtures and mocks only.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
cargo test --locked "$@"
