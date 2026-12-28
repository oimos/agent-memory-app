#!/usr/bin/env bash
# Start using CCMEM in one development project (trial-operation setup).
#
#   scripts/ccmem-start-project.sh [PROJECT_DIR] [--yes]
#
# What it does (same as docs/QUICKSTART.md §1-3):
#   1. checks ccmem and Claude Code (doctor, read-only)
#   2. enrolls PROJECT_DIR (default: current dir) with a private store outside the project
#   3. installs hooks with --scope project (writes PROJECT_DIR/.claude/settings.local.json only)
#   4. shows the retrieval strategy and status
# Shows dry-runs first and asks before changing anything (skip with --yes).
# It never installs global hooks, LaunchAgents or model jobs. Safe to re-run.
set -euo pipefail

yes=0
dir=""
for a in "$@"; do
  case "$a" in
    --yes|-y) yes=1 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) dir="$a" ;;
  esac
done

die() { echo "error: $*" >&2; exit 1; }
command -v ccmem >/dev/null || die "ccmem not found on PATH (install it to ~/.local/bin first)"
command -v jq >/dev/null || die "jq is required"

P="$(cd "${dir:-$PWD}" && pwd -P)" || die "no such directory: ${dir:-$PWD}"
case "$P" in
  "$HOME"|/|"$HOME/.claude"*|"$HOME/.local/share/ccmem"*) die "refusing to enroll $P" ;;
esac

name="$(basename "$P" | tr -c 'A-Za-z0-9._-\n' '-')"
data_root="${CCMEM_HOME:-$HOME/.local/share/ccmem}"
store="$data_root/projects/$name"

ask() {
  [ "$yes" = 1 ] && return 0
  printf '%s [y/N] ' "$1"
  read -r r
  [ "$r" = y ] || [ "$r" = Y ]
}

cd "$P"
echo "== project: $P"
echo "== store:   $store"

echo "== 1/4 doctor (read-only)"
doc="$(ccmem --json doctor || true)"
echo "$doc" | jq -r '.data.checks[]? | select(.check=="build" or .check=="claude_version") | "  \(.check): \(.level) \(.detail.source_digest // .detail.version // "")"' 2>/dev/null || true

echo "== 2/4 enroll"
if ccmem --json status >/dev/null 2>&1; then
  echo "  already enrolled; skipping init"
else
  ccmem init --path "$P" --store "$store" --name "$name" --dry-run
  ask "Enroll this project?" || die "aborted"
  ccmem init --path "$P" --store "$store" --name "$name"
fi

echo "== 3/4 hooks (project scope: $P/.claude/settings.local.json)"
ccmem hooks install --scope project --dry-run
ask "Install CCMEM hooks for this project only?" || die "aborted (project is enrolled; search still works via query-time sync)"
ccmem hooks install --scope project
ccmem hooks status

echo "== 4/4 check"
strategy="$(ccmem --json config show | jq -r '.. | .strategy? // empty' | head -1)"
echo "  retrieval strategy: ${strategy:-unknown}"
[ "$strategy" = "hybrid-evidence-v1" ] || echo "  note: expected hybrid-evidence-v1; see docs/QUICKSTART.md §3"
ccmem --json status | jq -c '.data | {events, open_gaps, pending_bytes_estimate, model_automation_enabled}'
ccmem --json verify | jq -c '{verify_ok: .data.ok}'

cat <<EOF

Done. Next:
  cd "$P" && claude          # state a decision, /exit, then ask about it in a new session
  ccmem search "<keyword>"   # from a terminal, to check it was captured
Stop using it:  cd "$P" && ccmem hooks uninstall --scope project
EOF
