#!/usr/bin/env bash
# End-to-end demo on synthetic data in a temporary HOME. No live LLM, no global install,
# no real transcripts, no real LaunchAgent (scheduler is shown as --dry-run only).
# Usage: scripts/demo.sh [--open-dashboard] [--keep]
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
OPEN=0; KEEP=0
for a in "$@"; do case "$a" in --open-dashboard) OPEN=1;; --keep) KEEP=1;; *) echo "unknown arg $a"; exit 2;; esac; done
(cd "$REPO" && cargo build --quiet)
BIN="$REPO/target/debug/ccmem"
D="$(mktemp -d /tmp/ccmem-demo.XXXXXX)"
export HOME="$D/fx/home" CCMEM_HOME="$D/data"
mkdir -p "$CCMEM_HOME"; chmod 700 "$CCMEM_HOME"
c() { echo; echo "\$ ccmem $*"; "$BIN" "$@"; }
A="$D/fx/work/project-a"
echo "Demo directory: $D"
"$BIN" --quiet fixture generate --out "$D/fx" --eval
cd "$A"
echo "== Enroll project A only (B stays unenrolled)"
CCMEM_NOW=2026-09-30T00:00:00Z c init --store "$D/stores/a"
c sync --all
c status
c doctor || true
echo "== Retrieval"
c search "認証方式" --limit 3
c search "AUTH_TIMEOUT_MS" --limit 3
c search "SENTINEL_B" --limit 3 || true   # project B content is never visible from A
c context --max-tokens 400
echo "== Integrations (dry-run only)"
"$BIN" --json hooks install --scope project --dry-run >/dev/null && echo "(hooks dry-run OK; nothing written)"
"$BIN" --json scheduler install --dry-run >/dev/null && echo "(scheduler dry-run OK; nothing written/loaded)"
echo "== Report and safe export"
mkdir -p "$D/out"
c report --out "$D/out/report.html"
c export --profile improvement --out "$D/out/bundle1" --days 3650
echo "== Mock encoding/consolidation (mock provider; no real model)"
cat > "$CCMEM_HOME/config.toml" <<CFG
[provider]
kind = "mock"
[encoding]
enabled = true
min_new_events = 2
[consolidation]
enabled = true
min_pending_summaries = 2
[budget]
automation_enabled = true
[evaluation]
enabled = true
CFG
c budget set --scope global --period monthly --model haiku --input-tokens 200000 --output-tokens 40000 --basis "demo synthetic allowance"
c jobs enqueue --type encode
c jobs run --max-jobs 10
GEN=$("$BIN" --json memory list | python3 -c 'import json,sys; g=[x["generation_id"] for x in json.load(sys.stdin)["data"]["generations"] if x["status"]=="staged"]; print(g[-1] if g else "")')
if [ -n "$GEN" ]; then "$BIN" --json memory diff "$GEN" >/dev/null && echo "(diff reviewed: $GEN)"; c memory activate "$GEN" --reason "demo review"; fi
c context --topic authentication --max-tokens 400
echo "== Replay / compare / candidate / rollback"
SNAP=$("$BIN" --json snapshot create --note demo | python3 -c 'import json,sys; print(json.load(sys.stdin)["data"]["snapshot"]["snapshot_id"])')
c replay --dataset "$REPO/datasets/synthetic-v1" --snapshot "$SNAP" --strategy word-v1 --out "$D/out/run-word"
c replay --dataset "$REPO/datasets/synthetic-v1" --snapshot "$SNAP" --strategy trigram-v1 --out "$D/out/run-trigram"
c compare --baseline "$D/out/run-word" --candidate "$D/out/run-trigram" --out "$D/out/compare"
c evaluate --dataset "$REPO/datasets/synthetic-v1" --snapshot "$SNAP" --mode raw_fts --max-cases 5 --out "$D/out/eval-mock"
c candidate propose --from-compare "$D/out/compare"
CAND=$("$BIN" --json candidate list | python3 -c 'import json,sys; c=[x["candidate_id"] for x in json.load(sys.stdin)["data"] if x["kind"]=="setting" and x["status"]=="proposed"]; print(c[0] if c else "")')
if [ -n "$CAND" ]; then
  c candidate activate "$CAND" --reason "demo: replay win reviewed"
  "$BIN" --json search "Redis" --limit 1 | python3 -c 'import json,sys; print("strategy now:", json.load(sys.stdin)["data"]["strategy"])'
  c candidate rollback "$CAND" --reason "demo rollback"
  "$BIN" --json search "Redis" --limit 1 | python3 -c 'import json,sys; print("strategy after rollback:", json.load(sys.stdin)["data"]["strategy"])'
fi
c export --profile improvement --out "$D/out/bundle2" --days 3650
if [ "$OPEN" = 1 ]; then echo "== Dashboard (Ctrl-C to stop)"; "$BIN" dashboard; fi
echo
echo "Outputs: $D/out"
if [ "$KEEP" = 1 ]; then echo "Cleanup: rm -rf '$D'"; else rm -rf "$D"; echo "Removed $D (use --keep to inspect)"; fi
