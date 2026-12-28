#!/usr/bin/env bash
# Synthetic benchmark: bulk corpus → sync / search latency and peak RSS (/usr/bin/time -l).
# Usage: scripts/bench.sh [sessions] [records_per_session]
set -euo pipefail
REPO="$(cd "$(dirname "$0")/.." && pwd)"
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
S="${1:-100}"; R="${2:-100}"
(cd "$REPO" && cargo build --release --quiet)
BIN="$REPO/target/release/ccmem"
D="$(mktemp -d /tmp/ccmem-bench.XXXXXX)"
export HOME="$D/home" CCMEM_HOME="$D/data"
mkdir -p "$HOME/.claude" "$D/proj" "$CCMEM_HOME"; chmod 700 "$CCMEM_HOME"
cd "$D/proj"
CCMEM_NOW=2026-09-30T00:00:00Z "$BIN" --quiet init --store "$D/store"
"$BIN" --quiet fixture bulk --claude-dir "$HOME/.claude" --project-root "$D/proj" --sessions "$S" --records "$R"
m() { local label="$1"; shift; /usr/bin/time -l "$@" >/dev/null 2>"$D/t"; awk -v l="$label" '/real/{r=$1} /maximum resident/{m=$1} END{printf "%-28s wall=%ss peak_rss=%.1fMiB\n", l, r, m/1048576}' "$D/t"; }
echo "corpus: $S sessions x $R records"
m "initial sync" "$BIN" --quiet sync --all
m "no-op sync" "$BIN" --quiet sync --all
for q in "error" "認証" "session cookie" "E0599"; do m "search '$q'" "$BIN" --quiet search "$q" --no-sync; done
for ev in SessionStart UserPromptSubmit Stop; do
  printf '{"hook_event_name":"%s","session_id":"bench-0001","cwd":"%s","prompt":"x","source":"startup"}' "$ev" "$D/proj" > "$D/in.json"
  /usr/bin/time -l "$BIN" hook < "$D/in.json" >/dev/null 2>"$D/t"; awk -v l="hook $ev" '/real/{r=$1} /maximum resident/{m=$1} END{printf "%-28s wall=%ss peak_rss=%.1fMiB\n", l, r, m/1048576}' "$D/t"
done
du -sh "$D/store" | awk '{print "store size: "$1}'
ls -l "$BIN" | awk '{printf "binary size: %.1fMiB\n", $5/1048576}'
rm -rf "$D"
