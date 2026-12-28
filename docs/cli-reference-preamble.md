## Conventions

- `--json` prints a versioned envelope: `{"schema_version":1,"ok":true,"data":...}` or
  `{"schema_version":1,"ok":false,"error":{"code","exit_code","message"}}`.
- Project selection: current directory, or `--project <id|alias|path>`. Unenrolled → exit 3.
- Time values: RFC 3339 (`2026-10-01T09:00:00Z`). `--until` is exclusive.
- Commands marked **[modifies settings]** write outside the CCMEM data root (Claude settings, LaunchAgents) — always run with `--dry-run` first.
  Commands marked **[may use model]** can consume model usage only when provider, approval and budget gates all allow it (default: blocked).

| Command | Marker |
|---|---|
| `hooks install/uninstall`, `scheduler install/uninstall`, `uninstall` | [modifies settings] |
| `jobs run`, `maintenance` (if automation enabled), `evaluate` | [may use model] |
| `purge` | irreversible deletion of captured data (preview with `--dry-run`) |

## Exit codes

| Code | Name | Meaning |
|---|---|---|
| 0 | ok | success |
| 1 | general | unexpected error |
| 2 | usage | invalid arguments / invalid dataset |
| 3 | not_enrolled | project not enrolled (or disabled) |
| 4 | policy_blocked | blocked by policy (e.g. evaluation/provider disabled, unsafe output path) |
| 5 | budget_blocked | no or insufficient budget allowance |
| 6 | conflict | lock held, output exists, state conflict (e.g. already activated) |
| 7 | integrity | digest/snapshot/bundle integrity failure |
| 8 | incompatible | runs not comparable (use `--allow-incompatible` for a labelled report) |
| 9 | not_found | unknown id/file |
| 10 | confirmation_required | destructive action without `--yes` |
