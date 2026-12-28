#!/usr/bin/env bash
# Reproducible release build + quality gates. No global installation, no network at test time.
set -euo pipefail
cd "$(dirname "$0")/.."
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
echo "== fmt";    cargo fmt --all -- --check
echo "== clippy"; cargo clippy --all-targets --locked -- -D warnings
echo "== test";   cargo test --locked
echo "== build";  cargo build --release --locked
# Frontend: the shipped dashboard UI is the dependency-free embedded bundle in ui-fallback/
# (embedded by build.rs). A React/Vite frontend is not part of this build (see docs/DECISIONS.md).
ls -l target/release/ccmem
echo "Built target/release/ccmem (not installed). Copy it onto PATH yourself if desired."
